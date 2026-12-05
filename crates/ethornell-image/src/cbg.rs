use crate::{DecodedImage, parse_cbg_metadata};
use ethornell_core::{EthornellError, Result};

pub(crate) mod bf_movie;

pub fn decode_cbg(data: &[u8]) -> Result<DecodedImage> {
    let meta = parse_cbg_metadata(data)?;
    let version = meta.version.unwrap_or(0);
    if version > 2 {
        return Err(EthornellError::UnsupportedFormat(format!(
            "CBG version {version} decode is not implemented"
        )));
    }
    match (version, meta.bpp) {
        (1, 8 | 16 | 24 | 32) | (2, 8 | 24 | 32) => {}
        bpp => {
            return Err(EthornellError::UnsupportedFormat(format!(
                "CBG version/bpp {bpp:?} is not supported"
            )));
        }
    }

    let mut decoder = CbgV2Decoder::new(data)?;
    decoder.unpack()
}

/// sub_465880's decoded CBG buffer: the original 16-byte image descriptor
/// followed by native BGR/word/gray bytes. This deliberately avoids a display
/// RGBA round-trip for 16-bit data.
pub fn decode_native_buffer(data: &[u8]) -> Result<Vec<u8>> {
    let meta = parse_cbg_metadata(data)?;
    let mut decoder = CbgV2Decoder::new(data)?;
    let pixels = if meta.version.unwrap_or(0) < 2 {
        let raw = decoder.unpack_v1_pixels()?;
        if meta.bpp == 24 {
            raw.chunks_exact(3)
                .flat_map(|p| [p[0], p[1], p[2], 0])
                .collect()
        } else {
            raw
        }
    } else {
        let image = decode_cbg(data)?;
        match meta.bpp {
            8 => image.rgba.chunks_exact(4).map(|p| p[0]).collect(),
            24 => image
                .rgba
                .chunks_exact(4)
                .flat_map(|p| [p[2], p[1], p[0]])
                .collect(),
            32 => image
                .rgba
                .chunks_exact(4)
                .flat_map(|p| [p[2], p[1], p[0], p[3]])
                .collect(),
            _ => unreachable!("decode_cbg validates bit depth"),
        }
    };
    let mut output = data[16..32].to_vec();
    if meta.version.unwrap_or(0) < 2 && meta.bpp == 24 {
        output[4..6].copy_from_slice(&32u16.to_le_bytes());
        output[8..10].copy_from_slice(&7u16.to_le_bytes());
    }
    output.extend_from_slice(&pixels);
    // The v2 24-bit target reports a four-byte allocation even though its
    // decoder writes packed BGR. Its uninitialized tail is zero-filled here.
    let bytes_per_pixel = if meta.bpp == 24 { 4 } else { meta.bpp / 8 };
    output.resize(
        16 + meta.width as usize * meta.height as usize * bytes_per_pixel as usize,
        0,
    );
    Ok(output)
}

#[derive(Debug, Clone)]
struct CbgHeader {
    width: u32,
    height: u32,
    bpp: u32,
    version: u32,
    intermediate_length: u32,
    enc_length: u32,
    check_sum: u8,
    check_xor: u8,
}

struct CbgV2Decoder<'a> {
    input: Reader<'a>,
    header: CbgHeader,
    key: u32,
}

impl<'a> CbgV2Decoder<'a> {
    fn new(data: &'a [u8]) -> Result<Self> {
        if data.len() < 0x30 || !data.starts_with(b"CompressedBG___") {
            return Err(EthornellError::UnsupportedFormat(
                "missing CompressedBG___ header".into(),
            ));
        }
        let meta = parse_cbg_metadata(data)?;
        let key = meta.key.unwrap_or(0);
        Ok(Self {
            input: Reader::at(data, 0x30),
            header: CbgHeader {
                width: meta.width,
                height: meta.height,
                bpp: meta.bpp,
                version: meta.version.unwrap_or(0),
                intermediate_length: meta.intermediate_length.unwrap_or(0),
                enc_length: meta.encoded_length.unwrap_or(0),
                check_sum: meta.checksum.unwrap_or(0) as u8,
                check_xor: meta.xor_check.unwrap_or(0) as u8,
            },
            key,
        })
    }

    fn unpack(&mut self) -> Result<DecodedImage> {
        if self.header.version < 2 {
            return self.unpack_v1();
        }
        self.unpack_v2()
    }

    fn unpack_v1_raw_unfiltered(&mut self) -> Result<(Vec<u8>, usize, usize)> {
        let encoded = self.read_encoded()?;
        let mut encoded_reader = Reader::new(&encoded);
        let weights = Self::read_weight_table(&mut encoded_reader, 0x100)?;
        let tree = HuffmanTree::new(&weights, false);
        let mut packed = vec![0u8; self.header.intermediate_length as usize];
        let mut bitstream = MsbBitStream::new(self.input.clone());
        tree.decode_bytes(&mut bitstream, &mut packed)?;

        let pixel_size = (self.header.bpp / 8) as usize;
        if pixel_size == 0 {
            return Err(EthornellError::Parse("CBG v1 pixel size is zero".into()));
        }
        let stride = self.header.width as usize * pixel_size;
        let mut sampled = vec![0u8; stride * self.header.height as usize];
        Self::unpack_zeros(&packed, &mut sampled);
        Ok((sampled, stride, pixel_size))
    }

    fn unpack_v1_pixels(&mut self) -> Result<Vec<u8>> {
        let (mut sampled, stride, pixel_size) = self.unpack_v1_raw_unfiltered()?;
        Self::reverse_average_sampling(
            &mut sampled,
            self.header.width as usize,
            self.header.height as usize,
            stride,
            pixel_size,
        );
        Ok(sampled)
    }

    fn unpack_v1(&mut self) -> Result<DecodedImage> {
        let width = self.header.width as usize;
        let height = self.header.height as usize;
        let (mut sampled, stride, pixel_size) = self.unpack_v1_raw_unfiltered()?;
        let rgba = match self.header.bpp {
            32 => {
                Self::reverse_average_sampling_bgra_to_rgba(&mut sampled, width, height);
                sampled
            }
            24 => {
                let mut rgba = vec![0u8; width * height * 4];
                Self::reverse_average_sampling_bgr_to_rgba(&sampled, &mut rgba, width, height);
                rgba
            }
            8 => {
                Self::reverse_average_sampling(&mut sampled, width, height, stride, pixel_size);
                let mut rgba = vec![0u8; width * height * 4];
                for (&v, dst) in sampled.iter().zip(rgba.chunks_exact_mut(4)) {
                    dst[0] = v;
                    dst[1] = v;
                    dst[2] = v;
                    dst[3] = 0xff;
                }
                rgba
            }
            16 => {
                Self::reverse_average_sampling(&mut sampled, width, height, stride, pixel_size);
                let mut rgba = vec![0u8; width * height * 4];
                for (src, dst) in sampled.chunks_exact(2).zip(rgba.chunks_exact_mut(4)) {
                    let pixel = u16::from_le_bytes([src[0], src[1]]);
                    let blue = ((pixel & 0x1f) as u32 * 255 / 31) as u8;
                    let green = (((pixel >> 5) & 0x3f) as u32 * 255 / 63) as u8;
                    let red = (((pixel >> 11) & 0x1f) as u32 * 255 / 31) as u8;
                    dst[0] = red;
                    dst[1] = green;
                    dst[2] = blue;
                    dst[3] = 0xff;
                }
                rgba
            }
            _ => unreachable!(),
        };
        Ok(DecodedImage {
            width: self.header.width,
            height: self.header.height,
            rgba,
        })
    }

    fn unpack_v2(&mut self) -> Result<DecodedImage> {
        if self.header.enc_length < 0x80 {
            return Err(EthornellError::Parse(format!(
                "invalid CBG v2 encoded length: {}",
                self.header.enc_length
            )));
        }
        let dct_data = self.read_encoded()?;
        let mut dct = [[0.0f32; 64]; 2];
        for i in 0..0x80usize {
            dct[i >> 6][i & 0x3f] = dct_data[i] as f32 * DCT_TABLE[i & 0x3f];
        }

        let base_offset = self.input.pos;
        let tree1 = HuffmanTree::new(&Self::read_weight_table(&mut self.input, 0x10)?, true);
        let tree2 = HuffmanTree::new(&Self::read_weight_table(&mut self.input, 0xb0)?, true);
        let width = ((self.header.width as i32 + 7) & !7).max(8);
        let height = ((self.header.height as i32 + 7) & !7).max(8);
        let y_blocks = height / 8;

        // sub_49D7B0 reads y_blocks + 1 offsets, counted from the start of
        // the weight tables. The engine's own encoder (sub_49C200) writes
        // only y_blocks of them for 24-bit images, so strips are addressed
        // from that start rather than from the end of the table.
        let mut offsets = Vec::with_capacity((y_blocks + 1) as usize);
        for _ in 0..=y_blocks {
            offsets.push(self.input.read_i32()?);
        }
        let input = &self.input.data[base_offset..];
        let pad_skip = ((width >> 3) + 7) >> 3;
        let mut output = vec![0u8; (width * height * 4) as usize];
        let block_decoder = BlockDecoder {
            input: &input,
            bpp: self.header.bpp as i32,
            width,
            tree1,
            tree2,
            dct,
        };

        let mut dst = 0i32;
        let mut color_scratch = Vec::new();
        for i in 0..y_blocks {
            let block_offset = offsets[i as usize] + pad_skip;
            let next_offset = if i + 1 == y_blocks {
                input.len() as i32
            } else {
                offsets[(i + 1) as usize]
            };
            if block_offset >= 0 && next_offset > block_offset {
                block_decoder.unpack_block_with_order(
                    block_offset,
                    next_offset - block_offset,
                    dst,
                    &mut output,
                    &mut color_scratch,
                    true,
                )?;
            }
            dst += width * 32;
        }

        let has_alpha = if self.header.bpp == 32 {
            block_decoder.unpack_alpha(offsets[y_blocks as usize], &mut output)?
        } else {
            false
        };
        if !has_alpha {
            for alpha in output.chunks_exact_mut(4).map(|px| &mut px[3]) {
                *alpha = 0xff;
            }
        }

        let row_bytes = self.header.width as usize * 4;
        let decoded_bytes = row_bytes * self.header.height as usize;
        let padded_row_bytes = width as usize * 4;
        if padded_row_bytes != row_bytes {
            for y in 0..self.header.height as usize {
                let src = y * padded_row_bytes;
                let dst = y * row_bytes;
                output.copy_within(src..src + row_bytes, dst);
            }
        }
        output.truncate(decoded_bytes);

        Ok(DecodedImage {
            width: self.header.width,
            height: self.header.height,
            rgba: output,
        })
    }

    fn unpack_zeros(input: &[u8], output: &mut [u8]) {
        let mut dst = 0usize;
        let mut dec_zero = false;
        let mut src = 0usize;
        while dst < output.len() {
            let mut code_length = 0usize;
            let mut count = 0usize;
            loop {
                if src >= input.len() {
                    return;
                }
                let code = input[src];
                src += 1;
                count |= ((code & 0x7f) as usize) << code_length;
                code_length += 7;
                if code & 0x80 == 0 {
                    break;
                }
            }
            if dst + count > output.len() {
                break;
            }
            if dec_zero {
                output[dst..dst + count].fill(0);
            } else {
                if src + count > input.len() {
                    break;
                }
                output[dst..dst + count].copy_from_slice(&input[src..src + count]);
                src += count;
            }
            dec_zero = !dec_zero;
            dst += count;
        }
    }

    /// Fused in-place reverse average sampling + BGRA->RGBA swap for 32-bit CBG v1.
    fn reverse_average_sampling_bgra_to_rgba(buf: &mut [u8], width: usize, height: usize) {
        if width == 0 || height == 0 {
            return;
        }
        let stride = width * 4;
        // Row 0: x = 0 unchanged (swap B/R), x >= 1 adds left neighbor.
        {
            let row = &mut buf[..stride];
            let mut l_b = row[0] as u32;
            let mut l_g = row[1] as u32;
            let mut l_r = row[2] as u32;
            let mut l_a = row[3] as u32;
            row[0] = l_r as u8;
            row[2] = l_b as u8;
            for px in row[4..].chunks_exact_mut(4) {
                l_b = px[0].wrapping_add(l_b as u8) as u32;
                l_g = px[1].wrapping_add(l_g as u8) as u32;
                l_r = px[2].wrapping_add(l_r as u8) as u32;
                l_a = px[3].wrapping_add(l_a as u8) as u32;
                px[0] = l_r as u8;
                px[1] = l_g as u8;
                px[2] = l_b as u8;
                px[3] = l_a as u8;
            }
        }
        for y in 1..height {
            let (prev_rows, cur_rows) = buf.split_at_mut(y * stride);
            let prev = &prev_rows[(y - 1) * stride..];
            let row = &mut cur_rows[..stride];
            // prev is already stored in RGBA order: [R, G, B, A].
            let mut l_b = row[0].wrapping_add(prev[2]) as u32;
            let mut l_g = row[1].wrapping_add(prev[1]) as u32;
            let mut l_r = row[2].wrapping_add(prev[0]) as u32;
            let mut l_a = row[3].wrapping_add(prev[3]) as u32;
            row[0] = l_r as u8;
            row[1] = l_g as u8;
            row[2] = l_b as u8;
            row[3] = l_a as u8;
            for (p, dst) in prev[4..].chunks_exact(4).zip(row[4..].chunks_exact_mut(4)) {
                l_b = dst[0].wrapping_add(((l_b + p[2] as u32) >> 1) as u8) as u32;
                l_g = dst[1].wrapping_add(((l_g + p[1] as u32) >> 1) as u8) as u32;
                l_r = dst[2].wrapping_add(((l_r + p[0] as u32) >> 1) as u8) as u32;
                l_a = dst[3].wrapping_add(((l_a + p[3] as u32) >> 1) as u8) as u32;
                dst[0] = l_r as u8;
                dst[1] = l_g as u8;
                dst[2] = l_b as u8;
                dst[3] = l_a as u8;
            }
        }
    }

    /// Fused reverse average sampling + 24-bit BGR -> 32-bit RGBA expansion.
    fn reverse_average_sampling_bgr_to_rgba(
        sampled: &[u8],
        rgba: &mut [u8],
        width: usize,
        height: usize,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let src_stride = width * 3;
        let dst_stride = width * 4;
        // Row 0
        {
            let src_row = &sampled[..src_stride];
            let dst_row = &mut rgba[..dst_stride];
            let mut l_b = src_row[0] as u32;
            let mut l_g = src_row[1] as u32;
            let mut l_r = src_row[2] as u32;
            dst_row[0] = l_r as u8;
            dst_row[1] = l_g as u8;
            dst_row[2] = l_b as u8;
            dst_row[3] = 0xff;
            for (s, d) in src_row[3..]
                .chunks_exact(3)
                .zip(dst_row[4..].chunks_exact_mut(4))
            {
                l_b = s[0].wrapping_add(l_b as u8) as u32;
                l_g = s[1].wrapping_add(l_g as u8) as u32;
                l_r = s[2].wrapping_add(l_r as u8) as u32;
                d[0] = l_r as u8;
                d[1] = l_g as u8;
                d[2] = l_b as u8;
                d[3] = 0xff;
            }
        }
        for y in 1..height {
            let src_row = &sampled[y * src_stride..(y + 1) * src_stride];
            let (prev_rows, cur_rows) = rgba.split_at_mut(y * dst_stride);
            let prev = &prev_rows[(y - 1) * dst_stride..];
            let dst_row = &mut cur_rows[..dst_stride];
            let mut l_b = src_row[0].wrapping_add(prev[2]) as u32;
            let mut l_g = src_row[1].wrapping_add(prev[1]) as u32;
            let mut l_r = src_row[2].wrapping_add(prev[0]) as u32;
            dst_row[0] = l_r as u8;
            dst_row[1] = l_g as u8;
            dst_row[2] = l_b as u8;
            dst_row[3] = 0xff;
            for ((s, p), d) in src_row[3..]
                .chunks_exact(3)
                .zip(prev[4..].chunks_exact(4))
                .zip(dst_row[4..].chunks_exact_mut(4))
            {
                l_b = s[0].wrapping_add(((l_b + p[2] as u32) >> 1) as u8) as u32;
                l_g = s[1].wrapping_add(((l_g + p[1] as u32) >> 1) as u8) as u32;
                l_r = s[2].wrapping_add(((l_r + p[0] as u32) >> 1) as u8) as u32;
                d[0] = l_r as u8;
                d[1] = l_g as u8;
                d[2] = l_b as u8;
                d[3] = 0xff;
            }
        }
    }

    fn reverse_average_sampling(
        output: &mut [u8],
        width: usize,
        height: usize,
        stride: usize,
        pixel_size: usize,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        // Row 0: x = 0 unchanged, x >= 1 adds left neighbor.
        for i in pixel_size..stride {
            output[i] = output[i].wrapping_add(output[i - pixel_size]);
        }
        match pixel_size {
            4 => {
                for y in 1..height {
                    let (prev_rows, cur_rows) = output.split_at_mut(y * stride);
                    let prev = &prev_rows[(y - 1) * stride..];
                    let row = &mut cur_rows[..stride];
                    row[0] = row[0].wrapping_add(prev[0]);
                    row[1] = row[1].wrapping_add(prev[1]);
                    row[2] = row[2].wrapping_add(prev[2]);
                    row[3] = row[3].wrapping_add(prev[3]);
                    let mut l0 = row[0] as u32;
                    let mut l1 = row[1] as u32;
                    let mut l2 = row[2] as u32;
                    let mut l3 = row[3] as u32;
                    let mut idx = 4;
                    while idx < stride {
                        l0 = row[idx].wrapping_add(((l0 + prev[idx] as u32) >> 1) as u8) as u32;
                        l1 = row[idx + 1]
                            .wrapping_add(((l1 + prev[idx + 1] as u32) >> 1) as u8)
                            as u32;
                        l2 = row[idx + 2]
                            .wrapping_add(((l2 + prev[idx + 2] as u32) >> 1) as u8)
                            as u32;
                        l3 = row[idx + 3]
                            .wrapping_add(((l3 + prev[idx + 3] as u32) >> 1) as u8)
                            as u32;
                        row[idx] = l0 as u8;
                        row[idx + 1] = l1 as u8;
                        row[idx + 2] = l2 as u8;
                        row[idx + 3] = l3 as u8;
                        idx += 4;
                    }
                }
            }
            3 => {
                for y in 1..height {
                    let (prev_rows, cur_rows) = output.split_at_mut(y * stride);
                    let prev = &prev_rows[(y - 1) * stride..];
                    let row = &mut cur_rows[..stride];
                    row[0] = row[0].wrapping_add(prev[0]);
                    row[1] = row[1].wrapping_add(prev[1]);
                    row[2] = row[2].wrapping_add(prev[2]);
                    let mut l0 = row[0] as u32;
                    let mut l1 = row[1] as u32;
                    let mut l2 = row[2] as u32;
                    let mut idx = 3;
                    while idx < stride {
                        l0 = row[idx].wrapping_add(((l0 + prev[idx] as u32) >> 1) as u8) as u32;
                        l1 = row[idx + 1]
                            .wrapping_add(((l1 + prev[idx + 1] as u32) >> 1) as u8)
                            as u32;
                        l2 = row[idx + 2]
                            .wrapping_add(((l2 + prev[idx + 2] as u32) >> 1) as u8)
                            as u32;
                        row[idx] = l0 as u8;
                        row[idx + 1] = l1 as u8;
                        row[idx + 2] = l2 as u8;
                        idx += 3;
                    }
                }
            }
            1 => {
                for y in 1..height {
                    let (prev_rows, cur_rows) = output.split_at_mut(y * stride);
                    let prev = &prev_rows[(y - 1) * stride..];
                    let row = &mut cur_rows[..stride];
                    let mut left = row[0].wrapping_add(prev[0]) as u32;
                    row[0] = left as u8;
                    for idx in 1..stride {
                        left = row[idx].wrapping_add(((left + prev[idx] as u32) >> 1) as u8) as u32;
                        row[idx] = left as u8;
                    }
                }
            }
            _ => {
                for y in 1..height {
                    let (prev_rows, cur_rows) = output.split_at_mut(y * stride);
                    let prev = &prev_rows[(y - 1) * stride..];
                    let row = &mut cur_rows[..stride];
                    for p in 0..pixel_size {
                        row[p] = row[p].wrapping_add(prev[p]);
                    }
                    for i in pixel_size..stride {
                        let avg = ((row[i - pixel_size] as u32) + (prev[i] as u32)) >> 1;
                        row[i] = row[i].wrapping_add(avg as u8);
                    }
                }
            }
        }
    }

    fn read_encoded(&mut self) -> Result<Vec<u8>> {
        let mut output = self.input.read_bytes(self.header.enc_length as usize)?;
        let mut sum = 0u8;
        let mut xor = 0u8;
        for byte in &mut output {
            *byte = byte.wrapping_sub(self.update_key());
            sum = sum.wrapping_add(*byte);
            xor ^= *byte;
        }
        if sum != self.header.check_sum || xor != self.header.check_xor {
            return Err(EthornellError::Parse(format!(
                "CBG checksum mismatch: sum={sum} expected={} xor={xor} expected={}",
                self.header.check_sum, self.header.check_xor
            )));
        }
        Ok(output)
    }

    fn update_key(&mut self) -> u8 {
        let v0 = 20021u32.wrapping_mul(self.key & 0xffff);
        let mut v1 = self.key >> 16;
        v1 = v1
            .wrapping_mul(20021)
            .wrapping_add(self.key.wrapping_mul(346));
        v1 = v1.wrapping_add(v0 >> 16) & 0xffff;
        self.key = (v1 << 16).wrapping_add(v0 & 0xffff).wrapping_add(1);
        v1 as u8
    }

    fn read_int(input: &mut Reader<'_>) -> Result<i32> {
        let mut value = 0i32;
        let mut code_length = 0;
        loop {
            let code = input.read_i8()?;
            if code_length >= 32 {
                return Err(EthornellError::Parse("CBG variable int is too long".into()));
            }
            value |= ((code & 0x7f) as i32) << code_length;
            code_length += 7;
            if code & -128 == 0 {
                break;
            }
        }
        Ok(value)
    }

    fn read_weight_table(input: &mut Reader<'_>, length: usize) -> Result<Vec<u32>> {
        let mut weights = Vec::with_capacity(length);
        for _ in 0..length {
            weights.push(Self::read_int(input)? as u32);
        }
        Ok(weights)
    }
}

struct BlockDecoder<'a> {
    input: &'a [u8],
    bpp: i32,
    width: i32,
    tree1: HuffmanTree,
    tree2: HuffmanTree,
    dct: [[f32; 64]; 2],
}

impl BlockDecoder<'_> {
    #[cfg(test)]
    fn unpack_block(&self, offset: i32, length: i32, dst: i32, output: &mut [u8]) -> Result<()> {
        let mut scratch = Vec::new();
        self.unpack_block_with_order(offset, length, dst, output, &mut scratch, false)
    }

    fn unpack_block_with_order(
        &self,
        offset: i32,
        length: i32,
        dst: i32,
        output: &mut [u8],
        color_data: &mut Vec<i16>,
        rgba_order: bool,
    ) -> Result<()> {
        let start = offset as usize;
        let end = offset.saturating_add(length) as usize;
        if end > self.input.len() || start >= end {
            return Ok(());
        }
        let mut reader = MsbBitStream::new(Reader::new(&self.input[start..end]));
        let block_size = CbgV2Decoder::read_int(&mut reader.input)?;
        if block_size == -1 {
            return Ok(());
        }
        if block_size < 0 || block_size as usize > 128 * 1024 * 1024 {
            return Err(EthornellError::Parse(format!(
                "invalid CBG block size: {block_size}"
            )));
        }

        // The codes run to the strip's last bit, as the target reads them
        // (sub_49FB40, sub_49FD70): the reader may already hold the last byte
        // while bits of it are still unread.
        let strip_bits = reader.input.data.len() * 8;
        color_data.clear();
        color_data.resize(block_size as usize, 0);
        let mut acc = 0i32;
        let mut i = 0i32;
        while i < block_size && reader.bits_used() < strip_bits {
            let count = self.tree1.decode_token(&mut reader)?;
            if count != 0 {
                let mut v = reader.get_bits(count as u32)? as i32;
                if (v >> (count - 1)) == 0 {
                    v = (-1 << count | v) + 1;
                }
                acc += v;
            }
            color_data[i as usize] = acc as i16;
            i += 64;
        }
        if (reader.cached_bits & 7) != 0 {
            reader.get_bits(reader.cached_bits & 7)?;
        }

        i = 0;
        while i < block_size && reader.bits_used() < strip_bits {
            let mut index = 1usize;
            while index < 64 && reader.bits_used() < strip_bits {
                let code = self.tree2.decode_token(&mut reader)?;
                if code == 0 {
                    break;
                }
                if code == 0xf {
                    index += 0x10;
                    continue;
                }
                index += code & 0xf;
                if index >= BLOCK_FILL_ORDER.len() {
                    break;
                }
                let bits = code >> 4;
                let mut v = reader.get_bits(bits as u32)? as i32;
                if bits != 0 && (v >> (bits - 1)) == 0 {
                    v = (-1 << bits | v) + 1;
                }
                let data_index = i as usize + BLOCK_FILL_ORDER[index] as usize;
                if data_index < color_data.len() {
                    color_data[data_index] = v as i16;
                }
                index += 1;
            }
            i += 64;
        }

        if self.bpp == 8 {
            self.decode_grayscale(color_data, dst, output)
        } else {
            self.decode_rgb(color_data, dst, output, rgba_order)
        }
    }

    fn decode_rgb(
        &self,
        data: &[i16],
        dst: i32,
        output: &mut [u8],
        rgba_order: bool,
    ) -> Result<()> {
        let block_count = self.width / 8;
        let width_usize = self.width as usize;
        let mut dst = dst as usize;
        for i in 0..block_count {
            let mut src = (i * 64) as usize;
            let mut ycbcr_block = [[0i16; 3]; 64];
            for channel in 0..3 {
                self.decode_dct(channel, data, src, &mut ycbcr_block)?;
                src += (self.width * 8) as usize;
            }
            for (j, ycbcr) in ycbcr_block.iter().enumerate() {
                let cy = ycbcr[0] as f32;
                let cb = ycbcr[1] as f32;
                let cr = ycbcr[2] as f32;
                let r = Self::float_to_byte(cy + 1.402f32 * cr - 178.956f32);
                let g = Self::float_to_byte(cy - 0.34414f32 * cb - 0.71414f32 * cr + 135.95984f32);
                let b = Self::float_to_byte(cy + 1.772f32 * cb - 226.316f32);
                let y = j >> 3;
                let x = j & 7;
                let p = (y * width_usize + x) * 4 + dst;
                if p + 2 < output.len() {
                    if rgba_order {
                        output[p] = r;
                        output[p + 1] = g;
                        output[p + 2] = b;
                    } else {
                        output[p] = b;
                        output[p + 1] = g;
                        output[p + 2] = r;
                    }
                }
            }
            dst += 32;
        }
        Ok(())
    }

    fn decode_grayscale(&self, data: &[i16], dst: i32, output: &mut [u8]) -> Result<()> {
        let block_count = self.width / 8;
        let mut dst = dst as usize;
        let mut src = 0usize;
        for _ in 0..block_count {
            let mut ycbcr_block = [[0i16; 3]; 64];
            self.decode_dct(0, data, src, &mut ycbcr_block)?;
            src += 64;
            for (j, block) in ycbcr_block.iter().enumerate() {
                let y = j >> 3;
                let x = j & 7;
                let p = (y * self.width as usize + x) * 4 + dst;
                if p + 2 < output.len() {
                    let value = block[0] as u8;
                    output[p] = value;
                    output[p + 1] = value;
                    output[p + 2] = value;
                }
            }
            dst += 32;
        }
        Ok(())
    }

    fn unpack_alpha(&self, offset: i32, output: &mut [u8]) -> Result<bool> {
        if offset < 0 || offset as usize >= self.input.len() {
            return Ok(false);
        }
        let mut input = Reader::new(&self.input[offset as usize..]);
        if input.read_i32()? != 1 {
            return Ok(false);
        }
        let mut dst = 3usize;
        let mut ctl = 1i32 << 1;
        while dst < output.len() {
            ctl >>= 1;
            if ctl == 1 {
                ctl = input.read_u8()? as i32 | 0x100;
            }
            if (ctl & 1) != 0 {
                let v = input.read_u16()? as i32;
                let mut x = v & 0x3f;
                if x > 0x1f {
                    x |= -0x40;
                }
                let mut y = (v >> 6) & 7;
                if y != 0 {
                    y |= -8;
                }
                let count = ((v >> 9) & 0x7f) + 3;
                let src = dst as isize + (x as isize + y as isize * self.width as isize) * 4;
                if src < 0 || src >= dst as isize {
                    return Ok(true);
                }
                let mut src = src as usize;
                for _ in 0..count {
                    if dst >= output.len() || src >= output.len() {
                        break;
                    }
                    output[dst] = output[src];
                    src += 4;
                    dst += 4;
                }
            } else {
                output[dst] = input.read_u8()?;
                dst += 4;
            }
        }
        Ok(true)
    }

    fn decode_dct(
        &self,
        channel: usize,
        data: &[i16],
        src: usize,
        output: &mut [[i16; 3]; 64],
    ) -> Result<()> {
        if src + 63 >= data.len() {
            return Ok(());
        }
        let d = if channel > 0 { 1 } else { 0 };
        let mut tmp = [[0f32; 8]; 8];
        for i in 0..8 {
            if data[src + 8 + i] == 0
                && data[src + 16 + i] == 0
                && data[src + 24 + i] == 0
                && data[src + 32 + i] == 0
                && data[src + 40 + i] == 0
                && data[src + 48 + i] == 0
                && data[src + 56 + i] == 0
            {
                let t = data[src + i] as f32 * self.dct[d][i];
                for row in &mut tmp {
                    row[i] = t;
                }
                continue;
            }
            let v1 = data[src + i] as f32 * self.dct[d][i];
            let v2 = data[src + 8 + i] as f32 * self.dct[d][8 + i];
            let v3 = data[src + 16 + i] as f32 * self.dct[d][16 + i];
            let v4 = data[src + 24 + i] as f32 * self.dct[d][24 + i];
            let v5 = data[src + 32 + i] as f32 * self.dct[d][32 + i];
            let v6 = data[src + 40 + i] as f32 * self.dct[d][40 + i];
            let v7 = data[src + 48 + i] as f32 * self.dct[d][48 + i];
            let v8 = data[src + 56 + i] as f32 * self.dct[d][56 + i];
            let v10 = v1 + v5;
            let v11 = v1 - v5;
            let v12 = v3 + v7;
            let v13 = (v3 - v7) * 1.414213562f32 - v12;
            let v1 = v10 + v12;
            let v7 = v10 - v12;
            let v3 = v11 + v13;
            let v5 = v11 - v13;
            let v14 = v2 + v8;
            let v15 = v2 - v8;
            let v16 = v6 + v4;
            let v17 = v6 - v4;
            let v8 = v14 + v16;
            let v11 = (v14 - v16) * 1.414213562f32;
            let v9 = (v17 + v15) * 1.847759065f32;
            let v10 = 1.082392200f32 * v15 - v9;
            let v13 = -2.613125930f32 * v17 + v9;
            let v6 = v13 - v8;
            let v4 = v11 - v6;
            let v2 = v10 + v4;
            tmp[0][i] = v1 + v8;
            tmp[1][i] = v3 + v6;
            tmp[2][i] = v5 + v4;
            tmp[3][i] = v7 - v2;
            tmp[4][i] = v7 + v2;
            tmp[5][i] = v5 - v4;
            tmp[6][i] = v3 - v6;
            tmp[7][i] = v1 - v8;
        }

        let mut dst = 0;
        for row in &tmp {
            let v10 = row[0] + row[4];
            let v11 = row[0] - row[4];
            let v12 = row[2] + row[6];
            let v13 = row[2] - row[6];
            let v14 = row[1] + row[7];
            let v15 = row[1] - row[7];
            let v16 = row[5] + row[3];
            let v17 = row[5] - row[3];
            let v13 = 1.414213562f32 * v13 - v12;
            let v1 = v10 + v12;
            let v7 = v10 - v12;
            let v3 = v11 + v13;
            let v5 = v11 - v13;
            let v8 = v14 + v16;
            let v11 = (v14 - v16) * 1.414213562f32;
            let v9 = (v17 + v15) * 1.847759065f32;
            let v10 = v9 - v15 * 1.082392200f32;
            let v13 = v9 - v17 * 2.613125930f32;
            let v6 = v13 - v8;
            let v4 = v11 - v6;
            let v2 = v10 - v4;
            output[dst][channel] = Self::float_to_short(v1 + v8);
            output[dst + 1][channel] = Self::float_to_short(v3 + v6);
            output[dst + 2][channel] = Self::float_to_short(v5 + v4);
            output[dst + 3][channel] = Self::float_to_short(v7 + v2);
            output[dst + 4][channel] = Self::float_to_short(v7 - v2);
            output[dst + 5][channel] = Self::float_to_short(v5 - v4);
            output[dst + 6][channel] = Self::float_to_short(v3 - v6);
            output[dst + 7][channel] = Self::float_to_short(v1 - v8);
            dst += 8;
        }
        Ok(())
    }

    fn float_to_short(f: f32) -> i16 {
        let a = 0x80 + ((f as i32) >> 3);
        if a <= 0 {
            0
        } else if a <= 0xff {
            a as i16
        } else if a < 0x180 {
            0xff
        } else {
            0
        }
    }

    fn float_to_byte(f: f32) -> u8 {
        if f >= 255.0 {
            0xff
        } else if f <= 0.0 {
            0
        } else {
            f as u8
        }
    }
}

const HUFFMAN_LUT_BITS: u32 = 11;
const HUFFMAN_LUT_SIZE: usize = 1 << HUFFMAN_LUT_BITS;
const HUFFMAN_LUT_MASK: u64 = (HUFFMAN_LUT_SIZE as u64) - 1;
const HUFFMAN_LUT_LEAF: u32 = 0x8000_0000;
const HUFFMAN_LUT_SHIFT_64: u32 = 64 - HUFFMAN_LUT_BITS;

#[derive(Debug)]
struct HuffmanNode {
    valid: bool,
    is_parent: bool,
    weight: u32,
    left_index: usize,
    right_index: usize,
}

#[derive(Debug)]
struct HuffmanTree {
    nodes: Vec<HuffmanNode>,
    /// Flat `HUFFMAN_LUT_BITS`-bit lookup table for fast MSB-first decoding:
    /// - bit 31 set: leaf entry `HUFFMAN_LUT_LEAF | (symbol << 8) | code_len`
    /// - bit 31 clear, non-zero: internal node index + 1 reached after consuming
    ///   `HUFFMAN_LUT_BITS` bits
    /// - 0: unreachable / invalid path
    lut: [u32; HUFFMAN_LUT_SIZE],
}

impl HuffmanTree {
    fn new(weights: &[u32], v2: bool) -> Self {
        let mut nodes = Vec::with_capacity(weights.len() * 2);
        let mut root_weight = 0u32;
        for &weight in weights {
            nodes.push(HuffmanNode {
                valid: weight != 0,
                is_parent: false,
                weight,
                left_index: 0,
                right_index: 0,
            });
            root_weight = root_weight.wrapping_add(weight);
        }
        if root_weight == 0 {
            nodes.push(HuffmanNode {
                valid: true,
                is_parent: true,
                weight: 0,
                left_index: 0,
                right_index: 0,
            });
            let mut tree = Self {
                nodes,
                lut: [0; HUFFMAN_LUT_SIZE],
            };
            tree.build_lut();
            return tree;
        }
        let mut child = [0usize; 2];
        loop {
            let mut weight = 0u32;
            for i in 0..2usize {
                let mut min_weight = u32::MAX;
                child[i] = usize::MAX;
                let mut n = 0usize;
                if v2 {
                    while n < nodes.len() {
                        if nodes[n].valid {
                            min_weight = nodes[n].weight;
                            child[i] = n;
                            n += 1;
                            break;
                        }
                        n += 1;
                    }
                    n = n.max(i + 1);
                }
                while n < nodes.len() {
                    if nodes[n].valid && nodes[n].weight < min_weight {
                        min_weight = nodes[n].weight;
                        child[i] = n;
                    }
                    n += 1;
                }
                if child[i] == usize::MAX {
                    continue;
                }
                nodes[child[i]].valid = false;
                weight = weight.wrapping_add(nodes[child[i]].weight);
            }
            nodes.push(HuffmanNode {
                valid: true,
                is_parent: true,
                weight,
                left_index: child[0],
                right_index: child[1],
            });
            if weight >= root_weight {
                break;
            }
        }
        let mut tree = Self {
            nodes,
            lut: [0; HUFFMAN_LUT_SIZE],
        };
        tree.build_lut();
        tree
    }

    fn build_lut(&mut self) {
        let Some(root) = self.nodes.len().checked_sub(1) else {
            return;
        };
        let mut stack = Vec::with_capacity(64);
        stack.push((root, 0u32, 0u32));
        while let Some((node_index, prefix, depth)) = stack.pop() {
            let Some(node) = self.nodes.get(node_index) else {
                continue;
            };
            if !node.is_parent {
                let shift = HUFFMAN_LUT_BITS - depth;
                let start = (prefix << shift) as usize;
                let end = start + (1usize << shift);
                let entry = HUFFMAN_LUT_LEAF | ((node_index as u32) << 8) | depth;
                self.lut[start..end].fill(entry);
            } else if depth == HUFFMAN_LUT_BITS {
                self.lut[prefix as usize] = (node_index as u32).saturating_add(1);
            } else {
                stack.push((node.right_index, (prefix << 1) | 1, depth + 1));
                stack.push((node.left_index, prefix << 1, depth + 1));
            }
        }
    }

    #[inline(always)]
    fn decode_token(&self, stream: &mut MsbBitStream<'_>) -> Result<usize> {
        if stream.cached_bits < HUFFMAN_LUT_BITS {
            stream.refill();
        }
        if stream.cached_bits >= HUFFMAN_LUT_BITS {
            let peek = ((stream.bits >> (stream.cached_bits - HUFFMAN_LUT_BITS)) & HUFFMAN_LUT_MASK)
                as usize;
            let entry = self.lut[peek];
            if entry & HUFFMAN_LUT_LEAF != 0 {
                stream.cached_bits -= entry & 0xff;
                return Ok(((entry & !HUFFMAN_LUT_LEAF) >> 8) as usize);
            }
            if entry != 0 {
                stream.cached_bits -= HUFFMAN_LUT_BITS;
                return self.decode_from_node(stream, (entry - 1) as usize);
            }
        }
        self.decode_from_node(stream, self.nodes.len().saturating_sub(1))
    }

    #[inline]
    fn decode_bytes(&self, stream: &mut MsbBitStream<'_>, out: &mut [u8]) -> Result<()> {
        let data = stream.input.data;
        let lut = &self.lut;
        let mut bit_pos = stream.input.pos * 8 - stream.cached_bits as usize;
        let mut i = 0usize;
        let out_len = out.len();
        // Fast path: 64-bit left-aligned window has >= 57 valid bits, enough for
        // 5 consecutive <= 11-bit LUT lookups (5 * 11 = 55 <= 57) with a single
        // load and zero refill checks between symbols.
        if data.len() >= 8 {
            let safe_byte_limit = data.len() - 8;
            while i + 5 <= out_len {
                let byte_pos = bit_pos >> 3;
                if byte_pos > safe_byte_limit {
                    break;
                }
                let raw = u64::from_be_bytes([
                    data[byte_pos],
                    data[byte_pos + 1],
                    data[byte_pos + 2],
                    data[byte_pos + 3],
                    data[byte_pos + 4],
                    data[byte_pos + 5],
                    data[byte_pos + 6],
                    data[byte_pos + 7],
                ]);
                let mut bits = raw << (bit_pos & 7);
                let mut consumed = 0usize;

                let e0 = lut[(bits >> HUFFMAN_LUT_SHIFT_64) as usize];
                if (e0 as i32) < 0 {
                    let l0 = (e0 & 0xff) as usize;
                    out[i] = (e0 >> 8) as u8;
                    bits <<= l0;
                    consumed += l0;
                    let e1 = lut[(bits >> HUFFMAN_LUT_SHIFT_64) as usize];
                    if (e1 as i32) < 0 {
                        let l1 = (e1 & 0xff) as usize;
                        out[i + 1] = (e1 >> 8) as u8;
                        bits <<= l1;
                        consumed += l1;
                        let e2 = lut[(bits >> HUFFMAN_LUT_SHIFT_64) as usize];
                        if (e2 as i32) < 0 {
                            let l2 = (e2 & 0xff) as usize;
                            out[i + 2] = (e2 >> 8) as u8;
                            bits <<= l2;
                            consumed += l2;
                            let e3 = lut[(bits >> HUFFMAN_LUT_SHIFT_64) as usize];
                            if (e3 as i32) < 0 {
                                let l3 = (e3 & 0xff) as usize;
                                out[i + 3] = (e3 >> 8) as u8;
                                bits <<= l3;
                                consumed += l3;
                                let e4 = lut[(bits >> HUFFMAN_LUT_SHIFT_64) as usize];
                                if (e4 as i32) < 0 {
                                    let l4 = (e4 & 0xff) as usize;
                                    out[i + 4] = (e4 >> 8) as u8;
                                    bit_pos += consumed + l4;
                                    i += 5;
                                    continue;
                                } else {
                                    bit_pos += consumed;
                                    i += 4;
                                }
                            } else {
                                bit_pos += consumed;
                                i += 3;
                            }
                        } else {
                            bit_pos += consumed;
                            i += 2;
                        }
                    } else {
                        bit_pos += consumed;
                        i += 1;
                    }
                }

                // Fallback for a single >11-bit symbol without leaving the fast loop.
                let byte_pos2 = bit_pos >> 3;
                if byte_pos2 > safe_byte_limit {
                    break;
                }
                let raw2 = u64::from_be_bytes([
                    data[byte_pos2],
                    data[byte_pos2 + 1],
                    data[byte_pos2 + 2],
                    data[byte_pos2 + 3],
                    data[byte_pos2 + 4],
                    data[byte_pos2 + 5],
                    data[byte_pos2 + 6],
                    data[byte_pos2 + 7],
                ]);
                let peek = ((raw2 << (bit_pos & 7)) >> HUFFMAN_LUT_SHIFT_64) as usize;
                let entry = lut[peek];
                let mut node_index = if entry != 0 {
                    bit_pos += HUFFMAN_LUT_BITS as usize;
                    (entry - 1) as usize
                } else {
                    self.nodes.len().saturating_sub(1)
                };
                loop {
                    let node = self.nodes.get(node_index).ok_or_else(|| {
                        EthornellError::Parse("CBG Huffman node out of range".into())
                    })?;
                    if !node.is_parent {
                        out[i] = node_index as u8;
                        i += 1;
                        break;
                    }
                    let bpos = bit_pos >> 3;
                    let byte = *data
                        .get(bpos)
                        .ok_or_else(|| EthornellError::Parse("CBG stream exhausted".into()))?;
                    let bit = ((byte >> (7 - (bit_pos & 7))) & 1) != 0;
                    bit_pos += 1;
                    node_index = if bit {
                        node.right_index
                    } else {
                        node.left_index
                    };
                }
            }
        }

        // Sync bit_pos back to MsbBitStream for the final tail bytes.
        let byte_pos = bit_pos >> 3;
        let bit_rem = (bit_pos & 7) as u32;
        if bit_rem == 0 {
            stream.input.pos = byte_pos;
            stream.bits = 0;
            stream.cached_bits = 0;
        } else {
            stream.input.pos = byte_pos + 1;
            stream.bits = u64::from(data[byte_pos]);
            stream.cached_bits = 8 - bit_rem;
        }

        for byte in &mut out[i..] {
            if stream.cached_bits < HUFFMAN_LUT_BITS {
                stream.refill();
            }
            if stream.cached_bits >= HUFFMAN_LUT_BITS {
                let peek = ((stream.bits >> (stream.cached_bits - HUFFMAN_LUT_BITS))
                    & HUFFMAN_LUT_MASK) as usize;
                let entry = self.lut[peek];
                if entry & HUFFMAN_LUT_LEAF != 0 {
                    stream.cached_bits -= entry & 0xff;
                    *byte = ((entry & !HUFFMAN_LUT_LEAF) >> 8) as u8;
                    continue;
                }
                if entry != 0 {
                    stream.cached_bits -= HUFFMAN_LUT_BITS;
                    *byte = self.decode_from_node(stream, (entry - 1) as usize)? as u8;
                    continue;
                }
            }
            *byte = self.decode_from_node(stream, self.nodes.len().saturating_sub(1))? as u8;
        }
        Ok(())
    }

    fn decode_from_node(
        &self,
        stream: &mut MsbBitStream<'_>,
        mut node_index: usize,
    ) -> Result<usize> {
        loop {
            let node = self
                .nodes
                .get(node_index)
                .ok_or_else(|| EthornellError::Parse("CBG Huffman node out of range".into()))?;
            if !node.is_parent {
                return Ok(node_index);
            }
            let bit = stream.get_next_bit()?;
            node_index = if bit {
                node.right_index
            } else {
                node.left_index
            };
        }
    }
}

#[derive(Clone)]
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn at(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }

    #[allow(dead_code)]
    fn remaining(&self) -> &'a [u8] {
        &self.data[self.pos.min(self.data.len())..]
    }

    fn read_bytes(&mut self, len: usize) -> Result<Vec<u8>> {
        if self.pos + len > self.data.len() {
            return Err(EthornellError::Parse("CBG stream exhausted".into()));
        }
        let out = self.data[self.pos..self.pos + len].to_vec();
        self.pos += len;
        Ok(out)
    }

    #[inline(always)]
    fn read_u8(&mut self) -> Result<u8> {
        let byte = *self
            .data
            .get(self.pos)
            .ok_or_else(|| EthornellError::Parse("CBG stream exhausted".into()))?;
        self.pos += 1;
        Ok(byte)
    }

    #[inline(always)]
    fn read_i8(&mut self) -> Result<i8> {
        Ok(self.read_u8()? as i8)
    }

    #[inline(always)]
    fn read_u16(&mut self) -> Result<u16> {
        let slice = self
            .data
            .get(self.pos..self.pos + 2)
            .ok_or_else(|| EthornellError::Parse("CBG stream exhausted".into()))?;
        self.pos += 2;
        Ok(u16::from_le_bytes([slice[0], slice[1]]))
    }

    #[inline(always)]
    fn read_i32(&mut self) -> Result<i32> {
        let slice = self
            .data
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| EthornellError::Parse("CBG stream exhausted".into()))?;
        self.pos += 4;
        Ok(i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }
}

struct MsbBitStream<'a> {
    input: Reader<'a>,
    bits: u64,
    cached_bits: u32,
}

impl<'a> MsbBitStream<'a> {
    fn new(input: Reader<'a>) -> Self {
        Self {
            input,
            bits: 0,
            cached_bits: 0,
        }
    }

    #[inline(always)]
    fn refill(&mut self) {
        if self.cached_bits <= 32 && self.input.pos + 4 <= self.input.data.len() {
            let d = &self.input.data[self.input.pos..self.input.pos + 4];
            let word = u32::from_be_bytes([d[0], d[1], d[2], d[3]]);
            self.bits = (self.bits << 32) | u64::from(word);
            self.input.pos += 4;
            self.cached_bits += 32;
            return;
        }
        while self.cached_bits <= 56 && self.input.pos < self.input.data.len() {
            self.bits = (self.bits << 8) | u64::from(self.input.data[self.input.pos]);
            self.input.pos += 1;
            self.cached_bits += 8;
        }
    }

    #[inline(always)]
    fn get_bits(&mut self, count: u32) -> Result<u32> {
        if count == 0 {
            return Ok(0);
        }
        if self.cached_bits < count {
            self.refill();
            if self.cached_bits < count {
                while self.cached_bits < count {
                    self.bits = (self.bits << 8) | u64::from(self.input.read_u8()?);
                    self.cached_bits += 8;
                }
            }
        }
        let mask = if count == 32 {
            u64::from(u32::MAX)
        } else {
            (1u64 << count) - 1
        };
        self.cached_bits -= count;
        Ok(((self.bits >> self.cached_bits) & mask) as u32)
    }

    /// The bits taken so far: `get_bits` fetches whole bytes ahead of them.
    #[inline(always)]
    fn bits_used(&self) -> usize {
        self.input.pos * 8 - self.cached_bits as usize
    }

    #[inline(always)]
    fn get_next_bit(&mut self) -> Result<bool> {
        if self.cached_bits == 0 {
            self.refill();
            if self.cached_bits == 0 {
                return Err(EthornellError::Parse("CBG stream exhausted".into()));
            }
        }
        self.cached_bits -= 1;
        Ok(((self.bits >> self.cached_bits) & 1) != 0)
    }
}

const DCT_TABLE: [f32; 64] = [
    1.00000000, 1.38703990, 1.30656302, 1.17587554, 1.00000000, 0.78569496, 0.54119611, 0.27589938,
    1.38703990, 1.92387950, 1.81225491, 1.63098633, 1.38703990, 1.08979023, 0.75066054, 0.38268343,
    1.30656302, 1.81225491, 1.70710683, 1.53635550, 1.30656302, 1.02655995, 0.70710677, 0.36047992,
    1.17587554, 1.63098633, 1.53635550, 1.38268340, 1.17587554, 0.92387950, 0.63637930, 0.32442334,
    1.00000000, 1.38703990, 1.30656302, 1.17587554, 1.00000000, 0.78569496, 0.54119611, 0.27589938,
    0.78569496, 1.08979023, 1.02655995, 0.92387950, 0.78569496, 0.61731654, 0.42521504, 0.21677275,
    0.54119611, 0.75066054, 0.70710677, 0.63637930, 0.54119611, 0.42521504, 0.29289323, 0.14931567,
    0.27589938, 0.38268343, 0.36047992, 0.32442334, 0.27589938, 0.21677275, 0.14931567, 0.07612047,
];

const BLOCK_FILL_ORDER: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

#[cfg(test)]
mod tests {
    use super::*;

    /// MSB-first bit writer, the inverse of `MsbBitStream`.
    #[derive(Default)]
    struct Bits {
        bytes: Vec<u8>,
        used: usize,
    }

    impl Bits {
        fn put(&mut self, value: u32, count: u32) {
            for shift in (0..count).rev() {
                if self.used.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                let bit = ((value >> shift) & 1) as u8;
                *self.bytes.last_mut().unwrap() |= bit << (7 - self.used % 8);
                self.used += 1;
            }
        }

        /// A symbol's code, read off the decoder's own tree, then its value
        /// bits.
        fn token(&mut self, tree: &HuffmanTree, symbol: usize, value: u32, bits: u32) {
            let mut pending = vec![(tree.nodes.len() - 1, 0, 0)];
            while let Some((index, code, length)) = pending.pop() {
                let node = &tree.nodes[index];
                if node.is_parent {
                    pending.push((node.left_index, code << 1, length + 1));
                    pending.push((node.right_index, code << 1 | 1, length + 1));
                } else if index == symbol {
                    self.put(code, length);
                    self.put(value, bits);
                    return;
                }
            }
            panic!("no code for symbol {symbol}");
        }

        fn align(&mut self) {
            self.used = self.used.next_multiple_of(8);
        }
    }

    #[test]
    fn a_strip_decodes_the_codes_in_its_last_byte() {
        // One 8x8 block of a 24-bit image: grey, with a horizontal Cr
        // coefficient that makes it redder on the left.
        let mut dc_weights = vec![0u32; 0x10];
        let mut ac_weights = vec![0u32; 0xb0];
        (dc_weights[0], dc_weights[1]) = (2, 1);
        (ac_weights[0], ac_weights[0x40]) = (3, 1);
        let tree1 = HuffmanTree::new(&dc_weights, true);
        let tree2 = HuffmanTree::new(&ac_weights, true);
        let mut bits = Bits::default();
        // DC differences of Y, Cb and Cr (symbol: the value's size).
        bits.token(&tree1, 1, 1, 1);
        bits.token(&tree1, 0, 0, 0);
        bits.token(&tree1, 0, 0, 0);
        bits.align();
        // AC codes, one byte: Y and Cb end at once, Cr has 15 at zigzag
        // position 1 (size 4, no zero run) and ends.
        bits.token(&tree2, 0, 0, 0);
        bits.token(&tree2, 0, 0, 0);
        bits.token(&tree2, 0x40, 15, 4);
        bits.token(&tree2, 0, 0, 0);
        assert_eq!(bits.used, 16);
        let mut strip = vec![0xc0, 0x01]; // 192 coefficients
        strip.extend(&bits.bytes);

        let decode = |strip: &[u8]| {
            let decoder = BlockDecoder {
                input: strip,
                bpp: 24,
                width: 8,
                tree1: HuffmanTree::new(&dc_weights, true),
                tree2: HuffmanTree::new(&ac_weights, true),
                dct: [DCT_TABLE; 2],
            };
            let mut bgra = vec![0u8; 8 * 8 * 4];
            decoder
                .unpack_block(0, strip.len() as i32, 0, &mut bgra)
                .unwrap();
            bgra
        };
        let bgra = decode(&strip);
        // The strip's last byte was fetched for Y's end code; Cb's end code
        // and Cr's coefficient follow in it.
        let red = |x: usize| bgra[x * 4 + 2];
        assert!(red(0) > red(7) + 4, "red {} .. {}", red(0), red(7));
        // Bytes after the strip's codes change nothing.
        let mut padded = strip.clone();
        padded.push(0);
        assert_eq!(bgra, decode(&padded));
    }

    #[test]
    fn huffman_decode_bytes_matches_tree_across_short_and_deep_codes() {
        // Fibonacci-like frequencies produce codes exceeding the 11-bit LUT depth
        // alongside short 1..11-bit codes, covering the 5-way fast path, >11-bit
        // fallback, and end-of-buffer tail decoding.
        let mut weights = vec![0u32; 256];
        let mut a = 1u32;
        let mut b = 1u32;
        for sym in 0..20 {
            weights[sym] = a;
            let next = a.saturating_add(b);
            a = b;
            b = next;
        }
        let tree = HuffmanTree::new(&weights, false);
        let expected: Vec<u8> = (0..128)
            .map(|i| ((i * 7 + (i / 5)) % 20) as u8)
            .collect();
        let mut bits = Bits::default();
        for &sym in &expected {
            bits.token(&tree, sym as usize, 0, 0);
        }
        let mut stream = MsbBitStream::new(Reader::new(&bits.bytes));
        let mut actual = vec![0u8; expected.len()];
        tree.decode_bytes(&mut stream, &mut actual).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn fused_reverse_average_sampling_matches_reference_rgba() {
        let (width, height) = (17usize, 9usize);
        // 32-bit BGRA -> RGBA fused path
        let mut raw_bgra: Vec<u8> = (0..width * height * 4)
            .map(|i| ((i.wrapping_mul(73) ^ (i >> 2)).wrapping_add(19)) as u8)
            .collect();
        let mut ref_bgra = raw_bgra.clone();
        CbgV2Decoder::reverse_average_sampling(&mut ref_bgra, width, height, width * 4, 4);
        let mut ref_rgba_32 = vec![0u8; width * height * 4];
        for (src, dst) in ref_bgra.chunks_exact(4).zip(ref_rgba_32.chunks_exact_mut(4)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = src[3];
        }
        CbgV2Decoder::reverse_average_sampling_bgra_to_rgba(&mut raw_bgra, width, height);
        assert_eq!(raw_bgra, ref_rgba_32);

        // 24-bit BGR -> RGBA fused path
        let raw_bgr: Vec<u8> = (0..width * height * 3)
            .map(|i| ((i.wrapping_mul(131) ^ (i >> 1)).wrapping_add(7)) as u8)
            .collect();
        let mut ref_bgr = raw_bgr.clone();
        CbgV2Decoder::reverse_average_sampling(&mut ref_bgr, width, height, width * 3, 3);
        let mut ref_rgba_24 = vec![0u8; width * height * 4];
        for (src, dst) in ref_bgr.chunks_exact(3).zip(ref_rgba_24.chunks_exact_mut(4)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = 0xff;
        }
        let mut fused_rgba_24 = vec![0u8; width * height * 4];
        CbgV2Decoder::reverse_average_sampling_bgr_to_rgba(
            &raw_bgr,
            &mut fused_rgba_24,
            width,
            height,
        );
        assert_eq!(fused_rgba_24, ref_rgba_24);
    }
}
