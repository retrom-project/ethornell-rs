//! Read native configuration as bounded PE data; never load or execute it.
//! Allocation sizes, SE bank bounds and BP pointer tags are independent.
use super::*;

#[path = "native_glyph_bridge.rs"]
mod glyph_bridge;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Capabilities {
    version: NativeVersion,
    regions: Option<(u32, u32)>,
    sound: Option<usize>,
    display_modes: Option<[(i32,i32);16]>,
    modern_tags: bool,
    fused_bp: bool,
    legacy_graph_extensions: bool,
    unicode_glyph_bridge: bool,
    legacy_utf8_strings: bool,
    abi_extensions: ethornell_vm::NativeAbiExtensions,
}

/// BGI's declared compatibility line is a baseline, not a complete native ABI.
/// 1.653.3, 1.686.4 and 1.687 all declare 1.72 but differ in their dispatchers.
/// Keep the executable version and observed layout alongside that declaration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NativeVersion {
    engine: Option<[u16; 4]>,
    compatibility: Option<[u16; 2]>,
}

fn unsupported(message: impl Into<String>) -> EthornellError {
    EthornellError::UnsupportedFormat(format!("native BGI profile: {}", message.into()))
}

fn version_parts<const N: usize>(text: &str) -> Option<[u16; N]> {
    let mut result = [0; N];
    let mut count = 0;
    for (i, part) in text.trim().split('.').enumerate() {
        if i >= N || part.is_empty() || !part.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        result[i] = part.parse().ok()?;
        count += 1;
    }
    (count >= 2).then_some(result)
}

impl NativeVersion {
    fn read(fixed: Option<[u16; 4]>, text: Option<&str>) -> Result<Self> {
        let mut result = Self { engine: fixed, compatibility: None };
        let Some(text) = text else { return Ok(result) };
        let text = text.trim();
        // Older resources use "1.69" or "ver 1.69 ( build : ... )";
        // current resources use "Version : ... - Compatibility : ...".
        // Himanatsu 1.571.1 and PureConnect 1.610.1 put Compatibility on
        // the next line; later builds use a hyphen in the same field.
        let (engine, compatibility) = if let Some((engine, compatibility)) = text.split_once("Compatibility") {
            let compatibility = compatibility.trim_start().strip_prefix(':')
                .ok_or_else(|| unsupported("malformed compatibility declaration"))?.trim();
            let engine = engine.trim_end().trim_end_matches('-').trim_end();
            (engine, Some(compatibility))
        } else {
            (text, None)
        };
        let engine = engine.strip_prefix("Version : ")
            .or_else(|| engine.strip_prefix("ver ")).unwrap_or(engine)
            .split_whitespace().next().unwrap_or_default();
        if let Some(parsed) = version_parts::<4>(engine) {
            // Old "build" suffixes are separate from the displayed version.
            let agrees = fixed.is_none_or(|fixed| fixed == parsed
                || (compatibility.is_none() && fixed[..2] == parsed[..2]));
            if !agrees { return Err(unsupported("fixed and string file versions disagree")); }
            result.engine = fixed.or(Some(parsed));
        } else if compatibility.is_some() {
            return Err(unsupported("malformed engine version"));
        }
        if let Some(text) = compatibility {
            let parsed = version_parts::<2>(text)
                .ok_or_else(|| unsupported("malformed compatibility version"))?;
            if !matches!(parsed, [1, 69] | [1, 71] | [1, 72]) {
                return Err(unsupported(format!("unrecognized Compatibility {text}")));
            }
            result.compatibility = Some(parsed);
        }
        Ok(result)
    }

    fn fused(self, width: usize, complete: bool, compact: bool, verified_x64_abi: bool) -> Result<bool> {
        // 1.685.3, 1.686.2 and NSM 1.686.4 omit D4..DF, unlike Triple Pairing
        // 1.687; pre-compact x64 builds such as 1.683.4 share the exact same
        // x64 ModernFused syscall dispatch tables (7F/81/90:9A/91/92/B0:C5/D0).
        // Structural PE table/handler verification confirms the ABI directly
        // rather than relying on a fragile per-patch allowlist; known audited
        // versions still enforce layout consistency against version metadata.
        let audited = matches!(
            self.engine,
            Some([1, 685, 3, 0] | [1, 686, 2, 0] | [1, 686, 4, 0] | [1, 687, 0, 0])
        );
        if audited && (width != 8 || !compact || self.compatibility.is_some_and(|c| c != [1, 72])) {
            return Err(unsupported(
                "declared 1.685.3/1.686.2/1.686.4/1.687 conflicts with native dispatch layout",
            ));
        }
        if width == 8 && compact && !complete && !audited && !verified_x64_abi {
            return Err(unsupported("unreviewed compact native ABI build"));
        }
        let fused = complete || (compact && (audited || verified_x64_abi)) || (width == 8 && verified_x64_abi);
        if fused && self.compatibility.is_some_and(|c| c != [1, 72]) {
            return Err(unsupported("fused dispatch conflicts with declared compatibility"));
        }
        Ok(fused)
    }
}

struct Executable<'a> {
    pe: pelite::PeFile<'a>,
    base: u64,
    width: usize,
}

impl<'a> Executable<'a> {
    fn code(&self, va: u64) -> Option<&'a [u8]> {
        self.section_bytes(va, 0x20000000)
    }

    fn section_bytes(&self, va: u64, characteristics: u32) -> Option<&'a [u8]> {
        let rva = u32::try_from(va.checked_sub(self.base)?).ok()?;
        let section = self.pe.section_headers().iter().find(|s| {
            s.Characteristics & characteristics == characteristics
                && rva >= s.VirtualAddress
                && rva - s.VirtualAddress < s.SizeOfRawData
        })?;
        self.pe
            .get_section_bytes(section)
            .ok()?
            .get((rva - section.VirtualAddress) as usize..)
    }

    fn tables(&self, required: &[usize], absent: &[usize]) -> Vec<Vec<u64>> {
        let mut found = Vec::new();
        for section in self.pe.section_headers() {
            let Ok(bytes) = self.pe.get_section_bytes(section) else {
                continue;
            };
            let size = 256 * self.width;
            for start in (0..bytes.len().saturating_sub(size).saturating_add(1)).step_by(self.width)
            {
                let Some(table) = bytes.get(start..start + size) else {
                    continue;
                };
                let pointer = |index: usize| {
                    table[index * self.width..(index + 1) * self.width]
                        .iter()
                        .enumerate()
                        .fold(0u64, |v, (i, b)| v | (u64::from(*b) << (i * 8)))
                };
                if absent.iter().all(|&i| pointer(i) == 0)
                    && required.iter().all(|&i| self.code(pointer(i)).is_some())
                {
                    found.push((0..256).map(pointer).collect());
                    if found.len() > 8 {
                        return Vec::new();
                    }
                }
            }
        }
        found
    }

    fn calls(&self, function: u64) -> Vec<u64> {
        let Some(bytes) = self.code(function) else {
            return Vec::new();
        };
        bytes[..bytes.len().min(96)]
            .windows(5)
            .enumerate()
            .filter_map(|(offset, bytes)| {
                if bytes[0] != 0xe8 {
                    return None;
                }
                let displacement = i32::from_le_bytes(bytes[1..5].try_into().ok()?);
                let address = function
                    .checked_add(offset as u64 + 5)?
                    .checked_add_signed(i64::from(displacement))?;
                self.code(address).map(|_| address)
            })
            .collect()
    }

    fn sound_bound(&self, function: u64) -> Option<usize> {
        let calls = self.calls(function);
        // A0:09 pops volume and channel, checks volume, then checks SE index.
        // FD 49B0B0, Lovepical 4E5F30, Dokai 1400E3210 use this order.
        if calls.len() < 4 || calls[0] != calls[1] {
            return None;
        }
        let bytes = self.code(calls[3])?;
        let mut bounds = bytes[..bytes.len().min(40)].windows(7).filter_map(|s| {
            match s {
                [0x81, 0xf9, a, b, c, d, 0x73] => {
                    Some(u32::from_le_bytes([*a, *b, *c, *d]) as usize)
                }
                [0x3d, a, b, c, d, 0x72, _] => Some(u32::from_le_bytes([*a, *b, *c, *d]) as usize),
                [0x83, 0xf8, bound, 0x72, ..] if *bound < 128 => Some(*bound as usize),
                _ => None,
            }
            .filter(|n| matches!(n, 64 | 128))
        });
        let bound = bounds.next()?;
        bounds.all(|other| other == bound).then_some(bound)
    }

    fn follow_thunks(&self, mut address: u64) -> Option<&'a [u8]> {
        for _ in 0..4 {
            let bytes = self.code(address)?;
            if bytes.first() != Some(&0xe9) {
                return Some(bytes);
            }
            let displacement = i32::from_le_bytes(bytes.get(1..5)?.try_into().ok()?);
            address = address
                .checked_add(5)?
                .checked_add_signed(i64::from(displacement))?;
        }
        None
    }

    fn legacy_graph_extensions(&self) -> bool {
        if self.width != 4 {
            return false;
        }
        // Confirm the old extended Graph91 table's two actual algorithms,
        // independently of IPL/title bytes (translations can change those).
        // Slot 4 (DCProcRegisterBmp) was added in BGI 1.658+ and slot 5 in
        // BGI 1.669+ while preserving the exact same Graph91:09/0A algorithms.
        self.tables(&[0, 3, 6, 9, 10, 11, 12, 13, 14, 15], &[1, 2, 7, 8])
            .iter()
            .any(|table| {
                let mode = self.calls(table[9]);
                let option = self.calls(table[10]);
                if mode.len() < 3
                    || option.len() < 4
                    || option[0] != option[1]
                    || option[0] != mode[0]
                {
                    return false;
                }
                let (Some(mode), Some(option)) =
                    (self.follow_thunks(mode[1]), self.follow_thunks(option[2]))
                else {
                    return false;
                };
                let mode = &mode[..mode.len().min(32)];
                let option = &option[..option.len().min(80)];
                // 464000 and 4631B0 implement the same unsigned mode<=1
                // policy with separate-return and shared-return codegen.
                // 408840 / 407F30 accept exactly these two keys, return 25
                // otherwise, and store both supplied values unchanged.
                let mode_guard = (mode.starts_with(&[0x83, 0xf9, 1, 0x77])
                    && mode.windows(3).any(|s| s == [0x33, 0xc0, 0xc3]))
                    || mode.starts_with(&[0x33, 0xc0, 0x83, 0xf9, 1, 0x77]);
                mode_guard
                    && mode.windows(2).any(|s| s == [0x89, 0x0d])
                    && mode.windows(6).any(|s| s == [0xb8, 1, 0, 0, 0, 0xc3])
                    && option.windows(6).any(|s| s == [0x81, 0xf9, 0, 0, 0x22, 1])
                    && option
                        .windows(6)
                        .any(|s| s == [0x81, 0xf9, 0, 0x16, 0x11, 0x80])
                    && option.windows(5).any(|s| s == [0xb8, 25, 0, 0, 0])
                    && option.windows(3).any(|s| s == [0x33, 0xc0, 0xc3])
                    && option.windows(2).filter(|s| *s == [0x89, 0x15]).count() >= 2
            })
    }

    fn legacy_utf8_strings(&self) -> bool {
        if self.width != 4 { return false; }
        // ESchoolLife 1.683: 81:00 -> 494970 -> 49E510. Identify the
        // original CP932/UTF-8 selector independently of translated IPL/title
        // bytes and of unrelated Graph91 additions in the same release.
        self.tables(
            &[0, 4, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 0x20, 0x21, 0x27, 0x28, 0x30, 0x60, 0x62, 0x68],
            &[5, 0x12, 0x13, 0x15, 0x1a, 0x1c, 0x22, 0x23, 0x24, 0x25, 0x26],
        ).iter().any(|table| {
            let calls = self.calls(table[0]);
            let Some(code) = calls.get(1).and_then(|&call| self.follow_thunks(call)) else { return false };
            let code = &code[..code.len().min(80)];
            let stores: Vec<(u32, u32)> = code.windows(10).filter_map(|bytes| {
                (bytes[..2] == [0xc7, 0x05]).then(|| (
                    u32::from_le_bytes(bytes[2..6].try_into().unwrap()),
                    u32::from_le_bytes(bytes[6..10].try_into().unwrap()),
                ))
            }).collect();
            stores.iter().any(|&(address, value)| value == 65001 && stores.contains(&(address, 932)))
                && stores.iter().any(|&(address, value)| value == 1 && stores.contains(&(address, 0)))
                && code.windows(3).any(|bytes| bytes == [0x83, 0xe9, 1])
                && code.windows(3).any(|bytes| bytes == [0x33, 0xc0, 0xc3])
                && code.windows(5).any(|bytes| bytes == [0xb8, 1, 0, 0, 0])
        })
    }

    fn read_group_table(&self, va: u64) -> Option<Vec<u64>> {
        if !matches!(self.width, 4 | 8) {
            return None;
        }
        let rva = u32::try_from(va.checked_sub(self.base)?).ok()?;
        let size = 256 * self.width;
        for section in self.pe.section_headers() {
            if section.Characteristics & 0x20000000 != 0 {
                continue;
            }
            if rva < section.VirtualAddress {
                continue;
            }
            let offset = (rva - section.VirtualAddress) as usize;
            let Ok(bytes) = self.pe.get_section_bytes(section) else {
                continue;
            };
            let Some(table) = bytes.get(offset..offset + size) else {
                continue;
            };
            let mut entries = Vec::with_capacity(256);
            let mut valid = 0usize;
            for chunk in table.chunks_exact(self.width) {
                let ptr = if self.width == 4 {
                    u64::from(u32::from_le_bytes(chunk.try_into().unwrap()))
                } else {
                    u64::from_le_bytes(chunk.try_into().unwrap())
                };
                if ptr != 0 {
                    if self.code(ptr).is_none() {
                        return None;
                    }
                    valid += 1;
                }
                entries.push(ptr);
            }
            return (valid >= 3).then_some(entries);
        }
        None
    }

    fn group_table(&self, bp_table: &[u64], group: usize) -> Option<Vec<u64>> {
        let handler = *bp_table.get(group)?;
        let code = self.code(handler)?;
        if self.width == 4 {
            let code = &code[..code.len().min(128)];
            for bytes in code.windows(4) {
                let candidate = u64::from(u32::from_le_bytes(bytes.try_into().unwrap()));
                if let Some(table) = self.read_group_table(candidate) {
                    return Some(table);
                }
            }
            return None;
        }
        let code = &code[..code.len().min(160)];
        for (offset, bytes) in code.windows(7).enumerate() {
            if matches!(bytes[0], 0x48 | 0x4c)
                && bytes[1] == 0x8d
                && (bytes[2] & 0xc7) == 0x05
            {
                let disp = i32::from_le_bytes(bytes[3..7].try_into().unwrap());
                let Some(candidate) = handler
                    .checked_add(offset as u64 + 7)
                    .and_then(|next| next.checked_add_signed(i64::from(disp)))
                else {
                    continue;
                };
                if let Some(table) = self.read_group_table(candidate) {
                    return Some(table);
                }
            }
        }
        None
    }

    fn handler_slice(&self, function: u64, table: &[u64], limit: usize) -> Option<&'a [u8]> {
        let bytes = self.code(function)?;
        let next_cap = table
            .iter()
            .copied()
            .filter(|&va| va > function)
            .min()
            .and_then(|next| usize::try_from(next - function).ok())
            .unwrap_or(limit);
        let mut slice = &bytes[..bytes.len().min(limit).min(next_cap)];
        for i in 0..slice.len().saturating_sub(1) {
            if slice[i] == 0xc3
                && (slice[i + 1] == 0xcc
                    || (i + 2 < slice.len() && slice[i + 1] == 0x90 && slice[i + 2] == 0x90))
            {
                slice = &slice[..=i];
                break;
            }
        }
        Some(slice)
    }

    /// Structurally verify that an x64 BP dispatch table exposes the audited
    /// `ModernFused` syscall dispatch tables (secondary `7F` buffer table,
    /// `81`/`91`/`92`/`B0`/`D0` extension slots, and status-returning `90:9A`),
    /// and when the 14 compact fused BP opcodes (`E2/E8..EA/F0..F2/F4/F5/F7..FB`)
    /// are present, verify their x64 frame-tag (`bts reg, 29`), packed width
    /// (`shr reg, 14` / `& 0x3fff`), and multiply shapes.
    fn verify_x64_modern_fused(&self, bp_table: &[u64], compact: bool) -> bool {
        if self.width != 8 {
            return false;
        }
        let has_all = |table: &[u64], slots: &[usize]| slots.iter().all(|&i| table[i] != 0);
        let Some(push_int) = self
            .calls_in_table_handler(bp_table[0], bp_table, 64)
            .last()
            .copied()
        else {
            return false;
        };
        let Some(t7f) = self.group_table(bp_table, 0x7f) else {
            return false;
        };
        let Some(t81) = self.group_table(bp_table, 0x81) else {
            return false;
        };
        let Some(t90) = self.group_table(bp_table, 0x90) else {
            return false;
        };
        let Some(t91) = self.group_table(bp_table, 0x91) else {
            return false;
        };
        let Some(t92) = self.group_table(bp_table, 0x92) else {
            return false;
        };
        let Some(tb0) = self.group_table(bp_table, 0xb0) else {
            return false;
        };
        let Some(td0) = self.group_table(bp_table, 0xd0) else {
            return false;
        };
        let tables_ok = has_all(
            &t7f,
            &[0x00, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x88, 0x89, 0x8a, 0x8b],
        ) && has_all(
            &t81,
            &[
                0x00, 0x06, 0x20, 0x21, 0x27, 0x34, 0x48, 0x66, 0x67, 0x6c, 0x80, 0x8c, 0x8d,
                0x8e, 0x8f, 0xb8, 0xb9, 0xd8, 0xda,
            ],
        ) && t90[0x9a] != 0
            && self
                .calls_in_table_handler(t90[0x9a], &t90, 256)
                .contains(&push_int)
            && has_all(&t91, &[0x04, 0xbc, 0xbd, 0xf8, 0xf9, 0xfa, 0xfb])
            && has_all(&t92, &[0x94, 0x95])
            && has_all(
                &tb0,
                &[
                    0x12, 0x1b, 0x1e, 0x1f, 0x2a, 0x60, 0x61, 0x62, 0x63, 0x66, 0x67, 0x68, 0x6a,
                    0x6c, 0x6d, 0x6f, 0xc5, 0xc8, 0xcf,
                ],
            )
            && has_all(
                &td0,
                &[0x62, 0x63, 0x71, 0x7b, 0xc0, 0xc1, 0xc2, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8],
            );
        if !tables_ok {
            return false;
        }
        if !compact {
            return true;
        }
        let has_bts29 = |s: &[u8]| {
            s.windows(4)
                .any(|w| w[0] == 0x0f && w[1] == 0xba && (0xe8..=0xef).contains(&w[2]) && w[3] == 0x1d)
        };
        let has_shr14 = |s: &[u8]| {
            s.windows(3)
                .any(|w| w[0] == 0xc1 && (0xe8..=0xef).contains(&w[1]) && w[2] == 0x0e)
        };
        let has_mask3fff = |s: &[u8]| s.windows(4).any(|w| w == [0xff, 0x3f, 0x00, 0x00]);
        let has_imul = |s: &[u8]| s.windows(2).any(|w| w == [0x0f, 0xaf]);
        let packed_ops = [0xe2, 0xe8, 0xe9, 0xea, 0xf0, 0xf1, 0xf2, 0xf4, 0xf5, 0xf7, 0xfa, 0xfb];
        let mul_ops = [0xf4, 0xf5, 0xf7, 0xf8, 0xf9, 0xfa, 0xfb];
        packed_ops.iter().all(|&op| {
            self.handler_slice(bp_table[op], bp_table, 320)
                .is_some_and(|s| has_bts29(s) && has_shr14(s) && has_mask3fff(s))
        }) && mul_ops.iter().all(|&op| {
            self.handler_slice(bp_table[op], bp_table, 320)
                .is_some_and(|s| has_bts29(s) && has_imul(s))
        })
    }

    fn calls_bounded(&self, function: u64, limit: usize) -> Vec<u64> {
        let Some(bytes) = self.code(function) else {
            return Vec::new();
        };
        bytes[..bytes.len().min(limit)]
            .windows(5)
            .enumerate()
            .filter_map(|(offset, bytes)| {
                if bytes[0] != 0xe8 {
                    return None;
                }
                let displacement = i32::from_le_bytes(bytes[1..5].try_into().ok()?);
                let address = function
                    .checked_add(offset as u64 + 5)?
                    .checked_add_signed(i64::from(displacement))?;
                self.code(address).map(|_| address)
            })
            .collect()
    }

    /// Collect direct `call rel32` targets inside a single table handler,
    /// bounded by the next handler VA in `table`, `limit`, and MSVC
    /// post-`ret` padding (`ret; int3` or `ret; nop; nop`) so short handlers
    /// (such as legacy `80:DC` or `80:EC`) never bleed into adjacent handlers.
    fn calls_in_table_handler(&self, function: u64, table: &[u64], limit: usize) -> Vec<u64> {
        let Some(bytes) = self.code(function) else {
            return Vec::new();
        };
        let next_cap = table
            .iter()
            .copied()
            .filter(|&va| va > function)
            .min()
            .and_then(|next| usize::try_from(next - function).ok())
            .unwrap_or(limit);
        let mut slice = &bytes[..bytes.len().min(limit).min(next_cap)];
        for i in 0..slice.len().saturating_sub(1) {
            if slice[i] == 0xc3
                && (slice[i + 1] == 0xcc
                    || (i + 2 < slice.len() && slice[i + 1] == 0x90 && slice[i + 2] == 0x90))
            {
                slice = &slice[..=i];
                break;
            }
        }
        slice
            .windows(5)
            .enumerate()
            .filter_map(|(offset, bytes)| {
                if bytes[0] != 0xe8 {
                    return None;
                }
                let displacement = i32::from_le_bytes(bytes[1..5].try_into().ok()?);
                let address = function
                    .checked_add(offset as u64 + 5)?
                    .checked_add_signed(i64::from(displacement))?;
                self.code(address).map(|_| address)
            })
            .collect()
    }

    fn detect_abi_extensions(&self, bp_table: &[u64]) -> ethornell_vm::NativeAbiExtensions {
        let mut ext = ethornell_vm::NativeAbiExtensions::default();
        if self.width != 4 {
            return ext;
        }
        // BP 0x00 pushes one immediate int; its last call is the push_int helper.
        // BP 0x11 (store_base) pops one int; its first call is the pop_int helper.
        let push_int = self
            .calls_in_table_handler(bp_table[0], bp_table, 64)
            .last()
            .copied();
        let pop_int = self
            .calls_in_table_handler(bp_table[0x11], bp_table, 64)
            .first()
            .copied();
        // In BGI 1.653 (3 runtime outputs), BP 0x6C has 4 static push_int calls
        // (value, double, and one per delimiter branch). Starting in 1.656,
        // BP 0x6C also pushes consumed byte width first (5 static calls).
        if let Some(push_int) = push_int {
            let pushes = self
                .calls_bounded(bp_table[0x6c], 140)
                .into_iter()
                .filter(|&target| target == push_int)
                .count();
            ext.bp6c_pushes_width = pushes >= 5;
        }
        // BGI 1.656+ BP 0x69 converts both operands to UTF-16 and runs a 16-bit
        // wide comparison (mov r16, [r32]; cmp r16, [r32] -> 0x66 0x8b / 0x66 0x3b).
        if let Some(code) = self.code(bp_table[0x69]) {
            let code = &code[..code.len().min(120)];
            ext.bp69_wide_compare = code.windows(2).any(|w| w == [0x66, 0x8b])
                && code.windows(2).any(|w| w == [0x66, 0x3b]);
        }
        let table_80 = self.group_table(bp_table, 0x80);
        // Sys80:28 (CreateDirectory) pops a single string pointer via pop_ptr
        // (either a dedicated wrapper or pop_int itself).
        let pop_ptr = table_80.as_ref().and_then(|table| {
            (table[0x28] != 0)
                .then(|| self.calls_in_table_handler(table[0x28], table, 64).first().copied())
                .flatten()
        });
        let count_pops = |function: u64, table: &[u64], limit: usize| -> usize {
            self.calls_in_table_handler(function, table, limit)
                .into_iter()
                .filter(|&target| Some(target) == pop_int || Some(target) == pop_ptr)
                .count()
        };
        if let Some(table) = table_80 {
            ext.sys80_03 = table[0x03] != 0;
            if let Some(push_int) = push_int {
                ext.sys80_3a_void = table[0x3a] != 0
                    && !self
                        .calls_in_table_handler(table[0x3a], &table, 128)
                        .contains(&push_int);
                ext.sys80_dc_void = table[0xdc] != 0
                    && !self
                        .calls_in_table_handler(table[0xdc], &table, 128)
                        .contains(&push_int);
            }
            // BGI <=1.588.3 uses 80:EC..EF for comap.dat / machine-ID (EC=0->1,
            // ED=1->1, EE=0->1, EF=1->1). BGI 1.636+ repurposed 80:EC..EE as
            // DLL extension calls (EC=2->1, ED=1->1, EE=6->1, EF=null).
            if table[0xef] != 0 {
                ext.sys80_ec_legacy = true;
            } else if table[0xec] != 0 {
                let ec_pops = count_pops(table[0xec], &table, 128);
                if table[0xed] != 0 && table[0xee] != 0 && ec_pops >= 2 {
                    ext.sys80_ec = true;
                } else if ec_pops == 0 {
                    ext.sys80_ec_legacy = true;
                }
            }
        }
        if let Some(table) = self.group_table(bp_table, 0x81) {
            ext.sys81_01 = table[0x01] != 0;
            ext.sys81_02 = table[0x02] != 0;
            ext.sys81_03 = table[0x03] != 0;
            ext.sys81_29_single_arg =
                table[0x29] != 0 && pop_int.is_some() && count_pops(table[0x29], &table, 128) == 1;
            ext.sys81_34 = table[0x34] != 0;
            ext.sys81_window_geometry =
                table[0x66] != 0 && table[0x67] != 0 && table[0x6c] != 0;
            ext.sys81_sentences = table[0x20] != 0
                && table[0x21] != 0
                && table[0x27] != 0
                && table[0xd8] != 0
                && table[0xda] != 0;
            ext.sys81_80 = table[0x80] != 0;
            ext.sys81_8c = table[0x8c] != 0
                && table[0x8d] != 0
                && table[0x8e] != 0
                && table[0x8f] != 0;
            ext.sys81_b8 = table[0xb8] != 0;
        }
        if let Some(table) = self.group_table(bp_table, 0x90) {
            ext.graph90_cd_two_arg =
                table[0xcd] != 0 && pop_int.is_some() && count_pops(table[0xcd], &table, 256) == 2;
        }
        if let Some(table) = self.group_table(bp_table, 0x91) {
            ext.graph91_04 = table[0x04] != 0;
            ext.graph91_0a = table[0x0a] != 0;
            ext.graph91_mf_movie = table[0xf8] != 0
                && table[0xf9] != 0
                && table[0xfa] != 0
                && table[0xfb] != 0;
        }
        if let Some(table) = self.group_table(bp_table, 0x92) {
            ext.graph92_0e = table[0x0e] != 0;
            ext.graph92_94 = table[0x94] != 0;
            ext.graph92_95 = table[0x95] != 0;
        }
        if let Some(table) = self.group_table(bp_table, 0xb0) {
            ext.user_b0_2a = table[0x2a] != 0;
            ext.user_b0_inspector = [
                0x60, 0x61, 0x62, 0x63, 0x66, 0x67, 0x68, 0x6a, 0x6c, 0x6d, 0x6f,
            ]
            .iter()
            .all(|&slot| table[slot] != 0);
            ext.user_b0_c5 = table[0xc5] != 0;
            ext.user_b0_c6 = table[0xc6] != 0;
            ext.user_b0_c8 = table[0xc8] != 0;
        }
        ext
    }

    fn display_modes(&self) -> Option<[(i32,i32);16]> {
        // 1.687 heights[16] at 1401CB780, widths[16] at 1401CB7C0.
        // Discover their values rather than treating later size IDs as aliases
        // for old modes. Both prefixes and all sixteen dimensions must agree.
        for section in self.pe.section_headers() {
            if section.Characteristics & 0x20000000 != 0 {continue;}
            let Ok(bytes)=self.pe.get_section_bytes(section) else {continue};
            for data in bytes.windows(128).step_by(4) {
                let word=|i:usize|i32::from_le_bytes(data[i*4..i*4+4].try_into().unwrap());
                if (0..5).any(|i|word(i)!=[240,480,600,768,576][i] || word(16+i)!=[320,640,800,1024,1024][i]) {continue;}
                let sizes=std::array::from_fn(|i|(word(16+i),word(i)));
                if sizes.iter().all(|&(w,h)|(1..=16384).contains(&w)&&(1..=16384).contains(&h)) {return Some(sizes);}
            }
        }
        None
    }

    fn regions(&self) -> Option<(u32, u32)> {
        let mut found = None;
        for section in self
            .pe
            .section_headers()
            .iter()
            .filter(|s| s.Characteristics & 0x20000000 != 0)
        {
            let Ok(bytes) = self.pe.get_section_bytes(section) else {
                continue;
            };
            for s in bytes.windows(48) {
                // x86 cdecl: push data; push code; push operand-ring; two stack LEAs;
                // call initialization.
                // x86 fastcall (BGI 1.636–1.647): push operand-ring; two (lea; push) pairs;
                // mov edx, data; mov ecx, code (or reversed); call initialization.
                // x64: stack data, r9d code, r8d ring.
                let pair = if self.width == 4
                    && s[0] == 0x68
                    && s[5] == 0x68
                    && s[10..15] == [0x68, 0, 0x10, 0, 0]
                    && s[15..17] == [0x8d, 0x95]
                    && s[21..23] == [0x8d, 0x8d]
                    && s[27] == 0xe8
                {
                    Some((
                        u32::from_le_bytes(s[6..10].try_into().ok()?),
                        u32::from_le_bytes(s[1..5].try_into().ok()?),
                    ))
                } else if self.width == 4
                    && s[0..5] == [0x68, 0, 0x10, 0, 0]
                    && s[5] == 0x8d
                    && matches!(s[6], 0x8d | 0x95)
                    && matches!(s[11], 0x51 | 0x52)
                    && s[12] == 0x8d
                    && matches!(s[13], 0x8d | 0x95)
                    && matches!(s[18], 0x51 | 0x52)
                    && s[29] == 0xe8
                {
                    if s[19] == 0xba && s[24] == 0xb9 {
                        Some((
                            u32::from_le_bytes(s[25..29].try_into().ok()?),
                            u32::from_le_bytes(s[20..24].try_into().ok()?),
                        ))
                    } else if s[19] == 0xb9 && s[24] == 0xba {
                        Some((
                            u32::from_le_bytes(s[20..24].try_into().ok()?),
                            u32::from_le_bytes(s[25..29].try_into().ok()?),
                        ))
                    } else {
                        None
                    }
                } else if self.width == 8
                    && s[..4] == [0xc7, 0x44, 0x24, 0x20]
                    && s[8..10] == [0x41, 0xb9]
                    && s[14..20] == [0x41, 0xb8, 0, 0x10, 0, 0]
                    && s[20..23] == [0x48, 0x8d, 0x54]
                    && s[25..29] == [0x48, 0x8d, 0x8c, 0x24]
                    && s[33] == 0xe8
                {
                    Some((
                        u32::from_le_bytes(s[10..14].try_into().ok()?),
                        u32::from_le_bytes(s[4..8].try_into().ok()?),
                    ))
                } else {
                    None
                };
                if let Some(pair) =
                    pair.filter(|&(code, data)| code == 0x800000 && data == 0x400000)
                {
                    if found.is_some_and(|old| old != pair) {
                        return None;
                    }
                    found = Some(pair);
                }
            }
        }
        found
    }
}

impl glyph_bridge::Image for Executable<'_> {
    fn code(&self, address: u64) -> Option<&[u8]> {
        Executable::code(self, address)
    }

    fn data(&self, address: u64) -> Option<&[u8]> {
        self.section_bytes(address, 0)
    }

    fn writable(&self, address: u64, size: u32) -> bool {
        let Some(rva) = address
            .checked_sub(self.base)
            .and_then(|v| u32::try_from(v).ok())
        else {
            return false;
        };
        self.pe.section_headers().iter().any(|s| {
            s.Characteristics & 0xa0000000 == 0x80000000
                && rva.checked_sub(s.VirtualAddress).is_some_and(|offset| {
                    offset
                        .checked_add(size)
                        .is_some_and(|end| end <= s.VirtualSize.max(s.SizeOfRawData))
                })
        })
    }
}

enum InspectOutcome {
    Ignored,
    Detected(Capabilities),
    /// Executable carries Ethornell's version resource, but its BP dispatch
    /// layout cannot be confirmed from the on-disk image.
    MissingDispatchLayout {
        version: NativeVersion,
        error: EthornellError,
        display_modes: Option<[(i32, i32); 16]>,
    },
}

fn versions_compatible(detected: NativeVersion, companion: NativeVersion) -> bool {
    let engine_ok = match (detected.engine, companion.engine) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    };
    let compat_ok = match (detected.compatibility, companion.compatibility) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    };
    engine_ok && compat_ok
}

fn inspect_image(bytes: &[u8]) -> Result<InspectOutcome> {
    let Ok(pe) = pelite::PeFile::from_bytes(bytes) else {
        return Ok(InspectOutcome::Ignored);
    };
    if pe.section_headers().as_slice().len() > 96
        || pe
            .section_headers()
            .iter()
            .map(|s| u64::from(s.SizeOfRawData))
            .sum::<u64>()
            > bytes.len() as u64 * 2
    {
        return Ok(InspectOutcome::Ignored);
    }
    let Ok(resources) = pe.resources() else { return Ok(InspectOutcome::Ignored) };
    let Ok(version) = resources.version_info() else { return Ok(InspectOutcome::Ignored) };
    if !version
        .translation()
        .iter()
        .any(|&lang| version.value(lang, "InternalName").as_deref() == Some("Ethornell"))
    {
        return Ok(InspectOutcome::Ignored);
    }
    let fixed = version.fixed().map(|fixed| {
        let v = fixed.dwFileVersion;
        [v.Major, v.Minor, v.Patch, v.Build]
    });
    let mut declared = None;
    for &lang in version.translation() {
        if let Some(text) = version.value(lang, "FileVersion") {
            let parsed = NativeVersion::read(fixed, Some(&text))?;
            if declared.is_some_and(|old| old != parsed) {
                return Err(unsupported("conflicting localized version declarations"));
            }
            declared = Some(parsed);
        }
    }
    let declared = declared.unwrap_or(NativeVersion::read(fixed, None)?);
    inspect_layout(pe, declared)
}

fn inspect_layout(pe: pelite::PeFile<'_>, version: NativeVersion) -> Result<InspectOutcome> {
    let (base, width) = match pe.optional_header() {
        pelite::Wrap::T32(h) => (u64::from(h.ImageBase), 4),
        pelite::Wrap::T64(h) => (h.ImageBase, 8),
    };
    let exe = Executable { pe, base, width };
    let tables = exe.tables(
        &[
            0, 1, 2, 4, 5, 6, 8, 9, 10, 11, 12, 16, 17, 20, 21, 22, 23, 128, 144, 145, 146,
            160, 176, 192, 255,
        ],
        &[7, 0x3d, 0x41, 0x72, 0x76],
    );
    // Early 1.69 (KiraKira table 484490) predates the 81 dispatcher.
    // Later compatibility-declaring builds still require that dispatcher.
    let tables: Vec<_> = tables.into_iter().filter(|t|
        version.compatibility.is_none() || exe.code(t[0x81]).is_some()).collect();
    let mut matched_bp_table: Option<&[u64]> = None;
    let mut tags = tables.iter().filter_map(|table| {
        let code = exe.code(table[4])?;
        let code = &code[..code.len().min(40)];
        // Native BP04: OR EAX,08000000/20000000, or BTS EAX,29 on x64.
        let old = code.windows(5).any(|s| s == [0x0d, 0, 0, 0, 8])
            // KiraKira BP04 at 43E670 uses the early 24-bit 0x12 frame
            // tag. Retain this family's existing canonical VM handling;
            // it must not be classified as the later 28-bit pointer ABI.
            || (version.compatibility.is_none()
                && matches!(version.engine, Some([1,69,_,_]))
                && code.windows(5).any(|s| s == [0x0d, 0, 0, 0, 0x12]));
        let modern = code.windows(5).any(|s| s == [0x0d, 0, 0, 0, 0x20])
            || code.windows(4).any(|s| s == [0x0f, 0xba, 0xe8, 29]);
        (old != modern).then(|| {
            matched_bp_table.get_or_insert(table.as_slice());
            modern
        })
    });
    let Some(modern_tags) = tags.next() else {
        return Ok(InspectOutcome::MissingDispatchLayout {
            version,
            error: unsupported("unrecognized BP pointer layout"),
            display_modes: exe.display_modes(),
        });
    };
    if tags.any(|other| other != modern_tags) {
        return Err(unsupported("conflicting BP pointer layouts"));
    }
    let sound_tables = exe.tables(
        &[
            0, 8, 9, 16, 17, 18, 20, 21, 22, 23, 24, 25, 28, 32, 33, 34, 35, 36, 37, 38, 39, 40,
            44, 47, 128, 129, 132, 133, 134, 192,
        ],
        &[1, 2, 3, 4, 5, 6, 7, 10, 11, 12, 13, 14, 15, 19],
    );
    let mut sound = sound_tables
        .iter()
        .filter_map(|table| exe.sound_bound(table[9]));
    let bound = sound.next();
    if sound.any(|other| Some(other) != bound) {
        return Err(unsupported("conflicting sound channel bounds"));
    }
    let complete = tables.iter().any(|t| [0xd4,0xd5,0xd6,0xd7,0xd8,0xda,0xdb,0xdc,0xdd,0xde,0xdf,0xf4,0xf5,0xfa,0xfb].iter().all(|&i| exe.code(t[i]).is_some()));
    let compact = tables.iter().any(|t| [0xe2,0xe8,0xe9,0xea,0xf0,0xf1,0xf2,0xf4,0xf5,0xf7,0xf8,0xf9,0xfa,0xfb].iter().all(|&i| exe.code(t[i]).is_some()));
    let verified_x64_abi = width == 8
        && modern_tags
        && matched_bp_table.is_some_and(|table| exe.verify_x64_modern_fused(table, compact));
    let fused_bp = version.fused(width, complete, compact, verified_x64_abi)?;
    if fused_bp && !modern_tags {
        return Err(unsupported("fused dispatch conflicts with BP pointer layout"));
    }
    let legacy_graph_extensions = exe.legacy_graph_extensions();
    let legacy_utf8_strings = exe.legacy_utf8_strings();
    let abi_extensions = if width == 4 {
        matched_bp_table
            .map(|table| exe.detect_abi_extensions(table))
            .unwrap_or_default()
    } else {
        ethornell_vm::NativeAbiExtensions::default()
    };
    Ok(InspectOutcome::Detected(Capabilities {
        version,
        regions: exe.regions(),
        sound: bound,
        display_modes: exe.display_modes(),
        modern_tags,
        fused_bp,
        legacy_graph_extensions,
        unicode_glyph_bridge: width == 4 && glyph_bridge::detect(&exe, &tables),
        legacy_utf8_strings,
        abi_extensions,
    }))
}

// The 32-bit launcher in Triple Pairing 1.687 embeds the complete x64
// Ethornell PE at file offset 0x48000. Inspect it as data, never load it.
// Require the same version-resource identity and verified dispatch shapes
// as a standalone engine; an arbitrary MZ sequence is not a native profile.
fn inspect_outcome(bytes: &[u8]) -> Result<InspectOutcome> {
    // A launcher may carry Ethornell's version resource but no VM. Give its
    // bounded embedded runtime a chance before reporting the outer error.
    let (mut detected, outer_missing, outer_error) = match inspect_image(bytes) {
        Ok(InspectOutcome::Ignored) => (None, None, None),
        Ok(InspectOutcome::Detected(caps)) => (Some(caps), None, None),
        Ok(missing @ InspectOutcome::MissingDispatchLayout { .. }) => (None, Some(missing), None),
        Err(error) => (None, None, Some(error)),
    };
    let mut candidates = 0;
    for (offset, magic) in bytes.windows(2).enumerate().skip(1) {
        if magic != b"MZ" || offset % 16 != 0 { continue; }
        let nested = &bytes[offset..];
        let Some(pe_offset) = nested.get(0x3c..0x40).and_then(|s| <[u8;4]>::try_from(s).ok()).map(u32::from_le_bytes) else { continue };
        if nested.get(pe_offset as usize..).and_then(|s| s.get(..4)) != Some(b"PE\0\0") { continue; }
        candidates += 1;
        if candidates > 8 { return Err(unsupported("too many embedded PE candidates")); }
        let caps = match inspect_image(nested)? {
            InspectOutcome::Ignored => continue,
            InspectOutcome::Detected(caps) => caps,
            InspectOutcome::MissingDispatchLayout { error, .. } => return Err(error),
        };
        if detected.is_some_and(|old| old != caps) { return Err(unsupported("conflicting embedded runtime profiles")); }
        detected = Some(caps);
    }
    if let Some(caps) = detected {
        return Ok(InspectOutcome::Detected(caps));
    }
    if let Some(error) = outer_error {
        return Err(error);
    }
    if let Some(missing) = outer_missing {
        return Ok(missing);
    }
    Ok(InspectOutcome::Ignored)
}

#[cfg(test)]
fn inspect(bytes: &[u8]) -> Result<Option<Capabilities>> {
    match inspect_outcome(bytes)? {
        InspectOutcome::Ignored => Ok(None),
        InspectOutcome::Detected(caps) => Ok(Some(caps)),
        InspectOutcome::MissingDispatchLayout { error, .. } => Err(error),
    }
}

enum ExecutableCapabilities {
    Confirmed(Capabilities),
    MultipleConfirmed(Vec<(String, Capabilities)>),
    Unavailable {
        error: Option<EthornellError>,
        display_modes: Option<[(i32, i32); 16]>,
    },
}

fn resolve_capabilities<I, F>(names: I, mut inspect_name: F) -> Result<ExecutableCapabilities>
where
    I: IntoIterator<Item = String>,
    F: FnMut(&str) -> Result<InspectOutcome>,
{
    let mut confirmed: Vec<(String, Capabilities)> = Vec::new();
    let mut deferred_missing = Vec::new();
    for name in names {
        match inspect_name(&name)? {
            InspectOutcome::Ignored => continue,
            InspectOutcome::Detected(caps) => {
                if !confirmed.iter().any(|(_, existing)| *existing == caps) {
                    confirmed.push((name, caps));
                }
            }
            InspectOutcome::MissingDispatchLayout { version, error, display_modes } => {
                deferred_missing.push((name, version, error, display_modes));
            }
        }
    }
    if !confirmed.is_empty() {
        for (name, version, error, _) in deferred_missing {
            let matches_any = confirmed
                .iter()
                .any(|(_, caps)| versions_compatible(caps.version, version));
            if matches_any {
                tracing::warn!(
                    executable = %name,
                    ?version,
                    %error,
                    "could not confirm Ethornell BP layout; using sibling runtime executable"
                );
            } else {
                tracing::warn!(
                    executable = %name,
                    ?version,
                    %error,
                    "ignoring unconfirmed/packed companion executable with different version in favor of confirmed runtime executable"
                );
            }
        }
        if confirmed.len() == 1 {
            return Ok(ExecutableCapabilities::Confirmed(confirmed.remove(0).1));
        }
        return Ok(ExecutableCapabilities::MultipleConfirmed(confirmed));
    }
    let mut identity = NativeVersion::default();
    let mut error = None;
    let mut display_modes = None;
    for (_, version, missing, sizes) in deferred_missing {
        if !versions_compatible(identity, version) {
            return Err(unsupported("conflicting native executable configurations"));
        }
        identity.engine = identity.engine.or(version.engine);
        identity.compatibility = identity.compatibility.or(version.compatibility);
        if let Some(sizes) = sizes {
            if display_modes.is_some_and(|old| old != sizes) {
                return Err(unsupported("conflicting native display mode tables"));
            }
            display_modes = Some(sizes);
        }
        error.get_or_insert(missing);
    }
    Ok(ExecutableCapabilities::Unavailable { error, display_modes })
}

fn disambiguate_confirmed_capabilities(
    candidates: Vec<(String, Capabilities)>,
    manager: &ResourceManager,
    bootstrap_name: &str,
    bootstrap: &[u8],
) -> Result<Capabilities> {
    let mut compatible = Vec::new();
    for (name, caps) in &candidates {
        let abi = selected_abi(caps);
        if script_api_profile::is_profile_compatible_with_scripts(
            manager,
            bootstrap_name,
            bootstrap,
            abi,
            caps.abi_extensions,
        )? {
            compatible.push((name.clone(), *caps));
        } else {
            tracing::info!(
                executable = %name,
                engine = ?caps.version.engine,
                ?abi,
                "excluding coexisting Ethornell executable incompatible with game BP scripts"
            );
        }
    }
    let mut pool = if !compatible.is_empty() {
        compatible
    } else {
        candidates
    };
    // When multiple coexisting executables are all compatible with the active
    // BP scripts (for example, original executable alongside a newer localized
    // engine backport), prefer the earliest engine version (the original game
    // executable), breaking ties by filename.
    pool.sort_by(|(name_a, caps_a), (name_b, caps_b)| {
        let key = |c: &Capabilities| {
            (
                c.version.engine.is_none(),
                c.version.engine.unwrap_or([u16::MAX; 4]),
                c.version.compatibility.unwrap_or([u16::MAX; 2]),
            )
        };
        key(caps_a).cmp(&key(caps_b)).then_with(|| name_a.cmp(name_b))
    });
    let (chosen_name, chosen) = pool.remove(0);
    tracing::info!(
        executable = %chosen_name,
        engine = ?chosen.version.engine,
        abi = ?selected_abi(&chosen),
        "selected native BGI profile among multiple coexisting executables"
    );
    Ok(chosen)
}

pub(super) enum ProfileInspection {
    Confirmed,
    Unavailable(Option<EthornellError>),
}

/// Static audit result for a native BGI executable image (read as bounded PE
/// data without loading or executing it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeProfileAudit {
    /// Not an Ethornell executable.
    Ignored,
    /// Confirmed Ethornell executable and resolved ABI capabilities.
    Confirmed {
        engine: Option<[u16; 4]>,
        compatibility: Option<[u16; 2]>,
        abi: ethornell_vm::NativeAbiProfile,
        modern_tags: bool,
        fused_bp: bool,
        regions: Option<(u32, u32)>,
        sound_channels: Option<usize>,
        has_display_modes: bool,
        legacy_graph_extensions: bool,
        unicode_glyph_bridge: bool,
        legacy_utf8_strings: bool,
        abi_extensions: ethornell_vm::NativeAbiExtensions,
    },
    /// Carries Ethornell's version resource, but its BP dispatch layout cannot
    /// be confirmed from the on-disk image (for example, packed executable or
    /// launcher stub).
    MissingDispatchLayout {
        engine: Option<[u16; 4]>,
        compatibility: Option<[u16; 2]>,
        error: String,
        has_display_modes: bool,
    },
}

fn selected_abi(caps: &Capabilities) -> ethornell_vm::NativeAbiProfile {
    let mut abi = ethornell_vm::NativeAbiProfile::Tayutama;
    if caps.legacy_graph_extensions && abi == ethornell_vm::NativeAbiProfile::Tayutama {
        abi = ethornell_vm::NativeAbiProfile::Anipani;
    }
    if caps.legacy_utf8_strings && abi == ethornell_vm::NativeAbiProfile::Tayutama {
        abi = ethornell_vm::NativeAbiProfile::Amachoco;
    }
    if caps.modern_tags {
        abi = if caps.fused_bp {
            ethornell_vm::NativeAbiProfile::ModernFused
        } else {
            ethornell_vm::NativeAbiProfile::Modern
        };
    }
    abi
}

/// Inspect raw executable bytes as bounded PE data and return the static
/// native profile audit result.
pub fn audit_executable_bytes(bytes: &[u8]) -> Result<NativeProfileAudit> {
    match inspect_outcome(bytes)? {
        InspectOutcome::Ignored => Ok(NativeProfileAudit::Ignored),
        InspectOutcome::Detected(caps) => Ok(NativeProfileAudit::Confirmed {
            engine: caps.version.engine,
            compatibility: caps.version.compatibility,
            abi: selected_abi(&caps),
            modern_tags: caps.modern_tags,
            fused_bp: caps.fused_bp,
            regions: caps.regions,
            sound_channels: caps.sound,
            has_display_modes: caps.display_modes.is_some(),
            legacy_graph_extensions: caps.legacy_graph_extensions,
            unicode_glyph_bridge: caps.unicode_glyph_bridge,
            legacy_utf8_strings: caps.legacy_utf8_strings,
            abi_extensions: caps.abi_extensions,
        }),
        InspectOutcome::MissingDispatchLayout {
            version,
            error,
            display_modes,
        } => Ok(NativeProfileAudit::MissingDispatchLayout {
            engine: version.engine,
            compatibility: version.compatibility,
            error: error.to_string(),
            has_display_modes: display_modes.is_some(),
        }),
    }
}

/// Inspect all non-installer `.exe` files in a game directory using the same
/// resolution rules as runtime startup.
pub fn audit_game_dir(root: &Path) -> Result<NativeProfileAudit> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| name.to_ascii_lowercase().ends_with(".exe"))
        .take(16)
        .collect();
    names.retain(|name| {
        let name = name.to_ascii_lowercase();
        !(name.contains("uninst")
            || name.contains("setup")
            || name == "bhvc.exe"
            || name == "bgiforinstalling.exe")
    });
    names.sort();
    let mut remaining = 64 * 1024 * 1024u64;
    let detected = resolve_capabilities(names, |name| {
        let path = root.join(name);
        use std::io::Read;
        let Some(bytes) = std::fs::File::open(path).ok().and_then(|file| {
            if !file
                .metadata()
                .ok()
                .is_some_and(|m| m.is_file() && m.len() <= remaining)
            {
                return None;
            }
            let mut bytes = Vec::new();
            file.take(remaining + 1).read_to_end(&mut bytes).ok()?;
            (bytes.len() as u64 <= remaining).then_some(bytes)
        }) else {
            return Ok(InspectOutcome::Ignored);
        };
        remaining = remaining.saturating_sub(bytes.len() as u64);
        inspect_outcome(&bytes)
    })?;
    match detected {
        ExecutableCapabilities::Confirmed(caps) => Ok(NativeProfileAudit::Confirmed {
            engine: caps.version.engine,
            compatibility: caps.version.compatibility,
            abi: selected_abi(&caps),
            modern_tags: caps.modern_tags,
            fused_bp: caps.fused_bp,
            regions: caps.regions,
            sound_channels: caps.sound,
            has_display_modes: caps.display_modes.is_some(),
            legacy_graph_extensions: caps.legacy_graph_extensions,
            unicode_glyph_bridge: caps.unicode_glyph_bridge,
            legacy_utf8_strings: caps.legacy_utf8_strings,
            abi_extensions: caps.abi_extensions,
        }),
        ExecutableCapabilities::MultipleConfirmed(candidates) => {
            let chosen = if let Ok(manager) = ResourceManager::open_game(root)
                && let Ok(bootstrap) = manager.read_decoded_from_archive("system.arc", "ipl._bp")
            {
                disambiguate_confirmed_capabilities(
                    candidates,
                    &manager,
                    "system.arc:ipl._bp",
                    &bootstrap,
                )?
            } else {
                let mut pool = candidates;
                pool.sort_by(|(name_a, caps_a), (name_b, caps_b)| {
                    (
                        caps_a.version.engine.is_none(),
                        caps_a.version.engine.unwrap_or([u16::MAX; 4]),
                        name_a,
                    )
                        .cmp(&(
                            caps_b.version.engine.is_none(),
                            caps_b.version.engine.unwrap_or([u16::MAX; 4]),
                            name_b,
                        ))
                });
                pool.remove(0).1
            };
            Ok(NativeProfileAudit::Confirmed {
                engine: chosen.version.engine,
                compatibility: chosen.version.compatibility,
                abi: selected_abi(&chosen),
                modern_tags: chosen.modern_tags,
                fused_bp: chosen.fused_bp,
                regions: chosen.regions,
                sound_channels: chosen.sound,
                has_display_modes: chosen.display_modes.is_some(),
                legacy_graph_extensions: chosen.legacy_graph_extensions,
                unicode_glyph_bridge: chosen.unicode_glyph_bridge,
                legacy_utf8_strings: chosen.legacy_utf8_strings,
                abi_extensions: chosen.abi_extensions,
            })
        }
        ExecutableCapabilities::Unavailable {
            error: Some(error),
            display_modes,
        } => Ok(NativeProfileAudit::MissingDispatchLayout {
            engine: None,
            compatibility: None,
            error: error.to_string(),
            has_display_modes: display_modes.is_some(),
        }),
        ExecutableCapabilities::Unavailable { error: None, .. } => Ok(NativeProfileAudit::Ignored),
    }
}

pub(super) fn apply(
    manager: &ResourceManager,
    bootstrap_name: &str,
    bootstrap: &[u8],
    profile: &mut NativeRuntimeProfile,
) -> Result<ProfileInspection> {
    let policy = file_policy::active();
    let mut names = if let Some(policy) = &policy {
        policy
            .enumerate("bgi-resource/*.exe", false, 16, false)
            .unwrap_or_default()
    } else {
        std::fs::read_dir(&manager.archives().root)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.to_ascii_lowercase().ends_with(".exe"))
            .take(16)
            .collect()
    };
    names.retain(|name| {
        let name = name.to_ascii_lowercase();
        !(name.contains("uninst")
            || name.contains("setup")
            || name == "bhvc.exe"
            || name == "bgiforinstalling.exe")
    });
    names.sort();
    let mut remaining = 64 * 1024 * 1024u64;
    let detected = resolve_capabilities(names, |name| {
        let bytes = if let Some(policy) = &policy {
            policy
                .read_resource(&format!("bgi-resource/{name}"), remaining)
                .ok()
        } else {
            let path = manager.archives().root.join(name);
            use std::io::Read;
            std::fs::File::open(path).ok().and_then(|file| {
                if !file
                    .metadata()
                    .ok()
                    .is_some_and(|m| m.is_file() && m.len() <= remaining)
                {
                    return None;
                }
                let mut bytes = Vec::new();
                file.take(remaining + 1).read_to_end(&mut bytes).ok()?;
                (bytes.len() as u64 <= remaining).then_some(bytes)
            })
        };
        let Some(bytes) = bytes else {
            return Ok(InspectOutcome::Ignored);
        };
        remaining = remaining.saturating_sub(bytes.len() as u64);
        inspect_outcome(&bytes)
    })?;
    let caps = match detected {
        ExecutableCapabilities::Confirmed(caps) => caps,
        ExecutableCapabilities::MultipleConfirmed(candidates) => {
            disambiguate_confirmed_capabilities(candidates, manager, bootstrap_name, bootstrap)?
        }
        ExecutableCapabilities::Unavailable { error, display_modes } => {
            profile.display_modes = display_modes;
            return Ok(ProfileInspection::Unavailable(error));
        }
    };
    if caps.version.compatibility.is_none() {
        tracing::info!(
            engine = ?caps.version.engine,
            "BGI Compatibility not declared; using executable dispatch-layout evidence"
        );
    }
    if let Some((code, data)) = caps.regions {
        profile.main_code_bytes = code;
        profile.main_data_bytes = data;
    }
    if let Some(channels) = caps.sound {
        profile.se_channels = channels;
    }
    profile.modern_pointer_tags = caps.modern_tags;
    profile.unicode_glyph_bridge = caps.unicode_glyph_bridge;
    profile.display_modes = caps.display_modes;
    profile.abi_extensions = caps.abi_extensions;
    if caps.legacy_graph_extensions && profile.abi == ethornell_vm::NativeAbiProfile::Tayutama {
        profile.abi = ethornell_vm::NativeAbiProfile::Anipani;
    }
    if caps.legacy_utf8_strings && profile.abi == ethornell_vm::NativeAbiProfile::Tayutama {
        profile.abi = ethornell_vm::NativeAbiProfile::Amachoco;
    }
    if caps.modern_tags {
        profile.abi = if caps.fused_bp { ethornell_vm::NativeAbiProfile::ModernFused } else { ethornell_vm::NativeAbiProfile::Modern };
        profile.modern_gradient_blur = true;
    }
    tracing::info!(?caps, "read native runtime configuration");
    Ok(ProfileInspection::Confirmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_pe_and_truncated_executables() {
        assert!(inspect(b"MZ").unwrap().is_none());
        assert!(inspect(&[0; 1024]).unwrap().is_none());
    }

    #[test]
    fn packed_or_launcher_companion_defers_to_unpacked_runtime_only_when_present() {
        let v169 = NativeVersion {
            engine: Some([1, 69, 0, 0]),
            compatibility: None,
        };
        let v1687 = NativeVersion {
            engine: Some([1, 687, 0, 0]),
            compatibility: Some([1, 72]),
        };
        let caps_169 = Capabilities {
            version: v169,
            regions: None,
            sound: None,
            display_modes: None,
            modern_tags: false,
            fused_bp: false,
            legacy_graph_extensions: false,
            unicode_glyph_bridge: false,
            legacy_utf8_strings: false,
            abi_extensions: ethornell_vm::NativeAbiExtensions::default(),
        };
        let caps_modern = Capabilities {
            version: v1687,
            modern_tags: true,
            fused_bp: true,
            ..caps_169
        };

        // Unpacked runtime before packed companion with matching version
        let resolved = resolve_capabilities(
            ["BGI.exe".to_string(), "KIRA.exe".to_string()],
            |name| match name {
                "BGI.exe" => Ok(InspectOutcome::Detected(caps_169)),
                "KIRA.exe" => Ok(InspectOutcome::MissingDispatchLayout {
                    version: v169,
                    error: unsupported("unrecognized BP pointer layout"),
                    display_modes: None,
                }),
                _ => Ok(InspectOutcome::Ignored),
            },
        )
        .unwrap();
        assert!(matches!(resolved, ExecutableCapabilities::Confirmed(caps) if caps == caps_169));

        // Packed companion (or versionless launcher) before unpacked runtime
        let resolved = resolve_capabilities(
            [
                "A_Packed.exe".to_string(),
                "Launcher.exe".to_string(),
                "BGI.exe".to_string(),
            ],
            |name| match name {
                "A_Packed.exe" => Ok(InspectOutcome::MissingDispatchLayout {
                    version: v169,
                    error: unsupported("unrecognized BP pointer layout"),
                    display_modes: None,
                }),
                "Launcher.exe" => Ok(InspectOutcome::MissingDispatchLayout {
                    version: NativeVersion::default(),
                    error: unsupported("unrecognized BP pointer layout"),
                    display_modes: None,
                }),
                "BGI.exe" => Ok(InspectOutcome::Detected(caps_169)),
                _ => Ok(InspectOutcome::Ignored),
            },
        )
        .unwrap();
        assert!(matches!(resolved, ExecutableCapabilities::Confirmed(caps) if caps == caps_169));

        // Independently identified display modes remain available to BP fallback.
        let display_modes = [(960, 540); 16];
        assert!(matches!(
            resolve_capabilities(["KIRA.exe".to_string()], |_| {
                Ok(InspectOutcome::MissingDispatchLayout {
                    version: v169,
                    error: unsupported("unrecognized BP pointer layout"),
                    display_modes: Some(display_modes),
                })
            })
            .unwrap(),
            ExecutableCapabilities::Unavailable { error: Some(error), display_modes: Some(sizes) }
                if sizes == display_modes && error.to_string().contains("unrecognized BP pointer layout")
        ));

        // A packed/unconfirmed companion with a different version (for example,
        // a localized PE-overlay wrapper shipped alongside the original engine)
        // defers to the confirmed unpacked runtime rather than blocking startup.
        let resolved = resolve_capabilities(
            ["BGI.exe".to_string(), "Other.exe".to_string()],
            |name| match name {
                "BGI.exe" => Ok(InspectOutcome::Detected(caps_169)),
                _ => Ok(InspectOutcome::MissingDispatchLayout {
                    version: v1687,
                    error: unsupported("unrecognized BP pointer layout"),
                    display_modes: None,
                }),
            },
        )
        .unwrap();
        assert!(matches!(resolved, ExecutableCapabilities::Confirmed(caps) if caps == caps_169));

        // Hard errors (e.g. malformed declaration) must not be masked by a sibling runtime
        assert!(
            resolve_capabilities(
                ["BGI.exe".to_string(), "Bad.exe".to_string()],
                |name| match name {
                    "BGI.exe" => Ok(InspectOutcome::Detected(caps_169)),
                    _ => Err(unsupported("unrecognized Compatibility 1.73")),
                },
            )
            .is_err()
        );

        // Multiple distinct unpacked runtimes are returned for BP-script disambiguation
        let resolved = resolve_capabilities(
            ["BGI.exe".to_string(), "Modern.exe".to_string()],
            |name| match name {
                "BGI.exe" => Ok(InspectOutcome::Detected(caps_169)),
                _ => Ok(InspectOutcome::Detected(caps_modern)),
            },
        )
        .unwrap();
        assert!(matches!(
            resolved,
            ExecutableCapabilities::MultipleConfirmed(ref list)
                if list.len() == 2 && list[0].1 == caps_169 && list[1].1 == caps_modern
        ));
    }

    #[test]
    fn compatibility_baseline_does_not_collapse_distinct_builds() {
        let himanatsu = NativeVersion::read(Some([1,571,1,0]), Some("Version : 1.571.1\r\nCompatibility : 1.71")).unwrap();
        assert_eq!(himanatsu.compatibility, Some([1,71]));
        assert!(!himanatsu.fused(4, false, false, false).unwrap());
        let pure = NativeVersion::read(Some([1,610,1,0]), Some("Version : 1.610.1\r\nCompatibility : 1.72")).unwrap();
        assert_eq!(pure.compatibility, Some([1,72]));
        let older = NativeVersion::read(Some([1,653,3,0]), Some("Version : 1.653.3 - Compatibility : 1.72")).unwrap();
        let b1683 = NativeVersion::read(Some([1,683,4,0]), Some("Version : 1.683.4 - Compatibility : 1.72")).unwrap();
        let b1685 = NativeVersion::read(Some([1,685,3,0]), Some("Version : 1.685.3 - Compatibility : 1.72")).unwrap();
        let b1686_2 = NativeVersion::read(Some([1,686,2,0]), Some("Version : 1.686.2 - Compatibility : 1.72")).unwrap();
        let nsm = NativeVersion::read(Some([1,686,4,0]), Some("Version : 1.686.4 - Compatibility : 1.72")).unwrap();
        let triple = NativeVersion::read(Some([1,687,0,0]), Some("Version : 1.687 - Compatibility : 1.72")).unwrap();
        let future = NativeVersion::read(Some([1,689,0,0]), Some("Version : 1.689.0 - Compatibility : 1.72")).unwrap();
        assert_eq!(older.compatibility, nsm.compatibility);
        assert_eq!(b1685.compatibility, nsm.compatibility);
        assert!(!older.fused(4, false, false, false).unwrap());
        assert!(!b1683.fused(8, false, false, false).unwrap());
        assert!(b1683.fused(8, false, false, true).unwrap());
        assert!(b1685.fused(8, false, true, false).unwrap());
        assert!(b1685.fused(4, false, true, false).is_err());
        assert!(b1685.fused(8, false, false, false).is_err());
        assert!(b1686_2.fused(8, false, true, true).unwrap());
        assert!(b1686_2.fused(4, false, true, false).is_err());
        assert!(b1686_2.fused(8, false, false, false).is_err());
        assert!(nsm.fused(8, false, true, false).unwrap());
        assert!(triple.fused(8, true, true, false).unwrap());
        assert!(nsm.fused(4, false, true, false).is_err());
        assert!(nsm.fused(8, false, false, false).is_err());
        // Unreviewed compact x64 build fails unless structurally verified.
        assert!(future.fused(8, false, true, false).is_err());
        assert!(future.fused(8, false, true, true).unwrap());
        assert!(NativeVersion::read(Some([1,687,0,0]), Some("Version : 1.686.4 - Compatibility : 1.72")).is_err());
        assert!(NativeVersion::read(None, Some("Version : 1.687 - Compatibility : 1.73")).is_err());
        assert!(NativeVersion::read(None, Some("Version : 1.687 - Compatibility : 1.72.0")).is_err());
        assert_eq!(NativeVersion::read(Some([1,69,444,2]), Some("ver 1.69 ( build : 444.2 )")).unwrap().engine, Some([1,69,444,2]));
        let missing_compat = NativeVersion::read(Some([1,686,4,0]), Some("Version : 1.686.4")).unwrap();
        assert_eq!(missing_compat.compatibility, None);
        assert!(missing_compat.fused(8, false, true, false).unwrap());
        let missing_metadata = NativeVersion::read(None, None).unwrap();
        assert_eq!(missing_metadata, NativeVersion::default());
        assert!(!NativeVersion::default().fused(4, false, false, false).unwrap());
    }

    #[test]
    #[ignore = "requires ETHORNELL_NATIVE_TEST_SOURCE; reads owner executable as data only"]
    fn inspects_authorized_native_version() {
        let bytes = std::fs::read(std::env::var_os("ETHORNELL_NATIVE_TEST_SOURCE").unwrap()).unwrap();
        let caps = inspect(&bytes).unwrap().expect("native runtime configuration");
        eprintln!("{caps:?}");
        match caps.version.engine {
            Some([1,683,4,0] | [1,685,3,0] | [1,686,2,0] | [1,686,4,0] | [1,687,0,0]) => assert!(caps.fused_bp),
            Some([1,653,3,0] | [1,69,0,0]) => assert!(!caps.fused_bp),
            _ => (),
        }
    }

    #[test]
    #[ignore = "requires ETHORNELL_NATIVE_TEST_SOURCE pointing to an authorized ESchoolLife executable"]
    fn legacy_utf8_profile_does_not_require_original_bootstrap_bytes() {
        let bytes = std::fs::read(std::env::var_os("ETHORNELL_NATIVE_TEST_SOURCE").unwrap()).unwrap();
        let caps = inspect(&bytes).unwrap().expect("native runtime configuration");
        assert!(caps.legacy_utf8_strings);
        assert!(!caps.modern_tags);
    }

    #[derive(Clone, Copy)]
    struct SyntheticPeSpec {
        dc_pushes: bool,
        s3a_pushes: bool,
        ec_mode: u8, // 0 = absent, 1 = legacy (0-pop + EF), 2 = modern (2-pop, no EF)
        s81_29_pops: usize,
        s81_80: bool,
        s81_8c: bool,
        s90_cd_pops: usize,
        s91_mf: bool,
    }

    fn build_synthetic_pe32(spec: SyntheticPeSpec) -> Vec<u8> {
        const IMAGE_BASE: u32 = 0x0040_0000;
        const TEXT_RVA: u32 = 0x1000;
        const DATA_RVA: u32 = 0x2000;
        const RSRC_RVA: u32 = 0x5000;
        const TEXT_RAW: usize = 0x200;
        const DATA_RAW: usize = 0x1200;
        const RSRC_RAW: usize = 0x3200;

        fn align4(v: usize) -> usize {
            (v + 3) & !3
        }
        fn wide(s: &str) -> Vec<u8> {
            s.encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect()
        }
        fn version_block(key: &str, vtype: u16, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
            let name = wide(key);
            let val_off = align4(6 + name.len());
            let child_off = align4(val_off + value.len());
            let total = child_off + children.iter().map(|c| align4(c.len())).sum::<usize>();
            let mut buf = vec![0u8; total];
            buf[0..2].copy_from_slice(&(total as u16).to_le_bytes());
            let vlen = if vtype == 1 { value.len() / 2 } else { value.len() };
            buf[2..4].copy_from_slice(&(vlen as u16).to_le_bytes());
            buf[4..6].copy_from_slice(&vtype.to_le_bytes());
            buf[6..6 + name.len()].copy_from_slice(&name);
            buf[val_off..val_off + value.len()].copy_from_slice(value);
            let mut pos = child_off;
            for c in children {
                buf[pos..pos + c.len()].copy_from_slice(c);
                pos += align4(c.len());
            }
            buf
        }

        let mut pe = vec![0u8; 0x3800];
        pe[0..2].copy_from_slice(b"MZ");
        pe[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        pe[0x84..0x86].copy_from_slice(&0x014cu16.to_le_bytes());
        pe[0x86..0x88].copy_from_slice(&3u16.to_le_bytes());
        pe[0x94..0x96].copy_from_slice(&0x00e0u16.to_le_bytes());
        pe[0x96..0x98].copy_from_slice(&0x0102u16.to_le_bytes());

        let opt = 0x98usize;
        pe[opt..opt + 2].copy_from_slice(&0x010bu16.to_le_bytes());
        for (at, val) in [
            (4, 0x1000u32),
            (8, 0x2000),
            (16, TEXT_RVA),
            (20, TEXT_RVA),
            (24, DATA_RVA),
            (28, IMAGE_BASE),
            (32, 0x1000),
            (36, 0x200),
            (56, 0x6000),
            (60, 0x200),
            (72, 0x10_0000),
            (76, 0x1000),
            (80, 0x10_0000),
            (84, 0x1000),
            (92, 16),
        ] {
            pe[opt + at..opt + at + 4].copy_from_slice(&val.to_le_bytes());
        }
        pe[opt + 40..opt + 42].copy_from_slice(&6u16.to_le_bytes());
        pe[opt + 48..opt + 50].copy_from_slice(&6u16.to_le_bytes());
        pe[opt + 68..opt + 70].copy_from_slice(&3u16.to_le_bytes());

        let sections: [(&[u8], u32, u32, u32, u32); 3] = [
            (b".text\0\0\0", TEXT_RVA, TEXT_RAW as u32, 0x1000, 0x6000_0020),
            (b".data\0\0\0", DATA_RVA, DATA_RAW as u32, 0x2000, 0xc000_0040),
            (b".rsrc\0\0\0", RSRC_RVA, RSRC_RAW as u32, 0x0600, 0x4000_0040),
        ];
        for (i, (name, rva, raw, sz, flags)) in sections.into_iter().enumerate() {
            let at = opt + 0xe0 + i * 40;
            pe[at..at + 8].copy_from_slice(name);
            pe[at + 8..at + 12].copy_from_slice(&sz.to_le_bytes());
            pe[at + 12..at + 16].copy_from_slice(&rva.to_le_bytes());
            pe[at + 16..at + 20].copy_from_slice(&sz.to_le_bytes());
            pe[at + 20..at + 24].copy_from_slice(&raw.to_le_bytes());
            pe[at + 36..at + 40].copy_from_slice(&flags.to_le_bytes());
        }

        let va_text = |off: usize| IMAGE_BASE + TEXT_RVA + off as u32;
        let va_data = |off: usize| IMAGE_BASE + DATA_RVA + off as u32;
        let emit_call = |pe: &mut [u8], from_off: usize, target_off: usize| {
            let disp = (target_off as i32) - (from_off as i32 + 5);
            pe[TEXT_RAW + from_off] = 0xe8;
            pe[TEXT_RAW + from_off + 1..TEXT_RAW + from_off + 5]
                .copy_from_slice(&disp.to_le_bytes());
        };

        // Helpers in .text
        let stub_ret = 0x00;
        let push_int = 0x10;
        let pop_int = 0x20;
        let pop_ptr = 0x30;
        let impl_fn = 0x40;
        for off in [stub_ret, push_int, pop_int, pop_ptr, impl_fn] {
            pe[TEXT_RAW + off] = 0xc3;
            pe[TEXT_RAW + off + 1] = 0xcc;
        }

        // BP handlers
        let bp_00 = 0x60; // calls push_int
        emit_call(&mut pe, bp_00, push_int);
        pe[TEXT_RAW + bp_00 + 5] = 0xc3;
        pe[TEXT_RAW + bp_00 + 6] = 0xcc;

        let bp_04 = 0x80; // old 0x08000000 pointer tag
        pe[TEXT_RAW + bp_04..TEXT_RAW + bp_04 + 7]
            .copy_from_slice(&[0x0d, 0, 0, 0, 8, 0xc3, 0xcc]);

        let bp_11 = 0xa0; // calls pop_int
        emit_call(&mut pe, bp_11, pop_int);
        pe[TEXT_RAW + bp_11 + 5] = 0xc3;
        pe[TEXT_RAW + bp_11 + 6] = 0xcc;

        // Table offsets inside .data (each table = 256*4 = 0x400 bytes)
        let bp_tbl_off = 0x000usize;
        let t80_off = 0x400usize;
        let t81_off = 0x800usize;
        let t90_off = 0xc00usize;
        let t91_off = 0x1000usize;

        // Dispatch stubs for groups 0x80, 0x81, 0x90, 0x91 referencing their tables
        let mut cursor = 0xc0usize;
        let mut group_stubs = [0usize; 4];
        for (idx, tbl_off) in [t80_off, t81_off, t90_off, t91_off].into_iter().enumerate() {
            group_stubs[idx] = cursor;
            // mov eax, [eax*4 + table_va]; ret; int3
            pe[TEXT_RAW + cursor..TEXT_RAW + cursor + 3].copy_from_slice(&[0x8b, 0x04, 0x85]);
            pe[TEXT_RAW + cursor + 3..TEXT_RAW + cursor + 7]
                .copy_from_slice(&va_data(tbl_off).to_le_bytes());
            pe[TEXT_RAW + cursor + 7] = 0xc3;
            pe[TEXT_RAW + cursor + 8] = 0xcc;
            cursor += 0x10;
        }

        // Write BP table
        let bp_required = [
            0, 1, 2, 4, 5, 6, 8, 9, 10, 11, 12, 16, 17, 20, 21, 22, 23, 0x69, 0x6c, 0x80, 0x81,
            0x90, 0x91, 0x92, 0xa0, 0xb0, 0xc0, 0xff,
        ];
        for id in bp_required {
            let fn_off = match id {
                0 => bp_00,
                4 => bp_04,
                0x11 => bp_11,
                0x80 => group_stubs[0],
                0x81 => group_stubs[1],
                0x90 => group_stubs[2],
                0x91 => group_stubs[3],
                _ => stub_ret,
            };
            let p = DATA_RAW + bp_tbl_off + id * 4;
            pe[p..p + 4].copy_from_slice(&va_text(fn_off).to_le_bytes());
        }

        let mut emit_handler = |pe: &mut [u8], pops: &[usize], pushes: bool| -> usize {
            let start = cursor;
            for &pop_fn in pops {
                emit_call(pe, cursor, pop_fn);
                cursor += 5;
            }
            emit_call(pe, cursor, impl_fn);
            cursor += 5;
            if pushes {
                emit_call(pe, cursor, push_int);
                cursor += 5;
            }
            pe[TEXT_RAW + cursor] = 0xc3;
            pe[TEXT_RAW + cursor + 1] = 0xcc;
            cursor = (cursor + 16) & !0xf;
            start
        };

        let set_entry = |pe: &mut [u8], tbl_off: usize, id: usize, fn_off: usize| {
            let p = DATA_RAW + tbl_off + id * 4;
            pe[p..p + 4].copy_from_slice(&va_text(fn_off).to_le_bytes());
        };

        // Populate group 0x80 table (>=3 valid entries)
        let h80_28 = emit_handler(&mut pe, &[pop_ptr], true);
        let h80_3a = emit_handler(&mut pe, &[pop_int, pop_ptr], spec.s3a_pushes);
        let h80_dc = emit_handler(&mut pe, &[pop_ptr, pop_int], spec.dc_pushes);
        set_entry(&mut pe, t80_off, 0x28, h80_28);
        set_entry(&mut pe, t80_off, 0x3a, h80_3a);
        set_entry(&mut pe, t80_off, 0xdc, h80_dc);
        match spec.ec_mode {
            1 => {
                let h_ec = emit_handler(&mut pe, &[], true);
                let h_ed = emit_handler(&mut pe, &[pop_ptr], true);
                let h_ee = emit_handler(&mut pe, &[], true);
                let h_ef = emit_handler(&mut pe, &[pop_int], true);
                set_entry(&mut pe, t80_off, 0xec, h_ec);
                set_entry(&mut pe, t80_off, 0xed, h_ed);
                set_entry(&mut pe, t80_off, 0xee, h_ee);
                set_entry(&mut pe, t80_off, 0xef, h_ef);
            }
            2 => {
                let h_ec = emit_handler(&mut pe, &[pop_ptr, pop_ptr], true);
                let h_ed = emit_handler(&mut pe, &[pop_int], true);
                let h_ee = emit_handler(&mut pe, &[pop_int, pop_int, pop_int, pop_int, pop_int, pop_ptr], true);
                set_entry(&mut pe, t80_off, 0xec, h_ec);
                set_entry(&mut pe, t80_off, 0xed, h_ed);
                set_entry(&mut pe, t80_off, 0xee, h_ee);
            }
            _ => {}
        }

        // Populate group 0x81 table
        set_entry(&mut pe, t81_off, 0x28, stub_ret);
        set_entry(&mut pe, t81_off, 0x2a, stub_ret);
        set_entry(&mut pe, t81_off, 0x30, stub_ret);
        let h81_29 = if spec.s81_29_pops == 1 {
            emit_handler(&mut pe, &[pop_int], true)
        } else {
            emit_handler(&mut pe, &[pop_int, pop_ptr], true)
        };
        set_entry(&mut pe, t81_off, 0x29, h81_29);
        if spec.s81_80 {
            set_entry(&mut pe, t81_off, 0x80, stub_ret);
        }
        if spec.s81_8c {
            for id in 0x8c..=0x8f {
                set_entry(&mut pe, t81_off, id, stub_ret);
            }
        }

        // Populate group 0x90 table
        set_entry(&mut pe, t90_off, 0x00, stub_ret);
        set_entry(&mut pe, t90_off, 0x01, stub_ret);
        set_entry(&mut pe, t90_off, 0x02, stub_ret);
        if spec.s90_cd_pops > 0 {
            let pops = vec![pop_int; spec.s90_cd_pops];
            let h90_cd = emit_handler(&mut pe, &pops, false);
            set_entry(&mut pe, t90_off, 0xcd, h90_cd);
        }

        // Populate group 0x91 table
        set_entry(&mut pe, t91_off, 0x03, stub_ret);
        set_entry(&mut pe, t91_off, 0x06, stub_ret);
        set_entry(&mut pe, t91_off, 0x0b, stub_ret);
        if spec.s91_mf {
            for id in 0xf8..=0xfb {
                set_entry(&mut pe, t91_off, id, stub_ret);
            }
        }

        // Build minimal RT_VERSION resource with InternalName = "Ethornell"
        let mut fixed = vec![0u8; 52];
        fixed[0..4].copy_from_slice(&0xfeef_04bdu32.to_le_bytes());
        fixed[4..8].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        fixed[24..28].copy_from_slice(&0x3fu32.to_le_bytes());
        fixed[32..36].copy_from_slice(&0x0004_0004u32.to_le_bytes());
        fixed[36..40].copy_from_slice(&1u32.to_le_bytes());
        let strings = version_block(
            "StringFileInfo",
            1,
            &[],
            &[version_block(
                "040904B0",
                1,
                &[],
                &[version_block("InternalName", 1, &wide("Ethornell"), &[])],
            )],
        );
        let vars = version_block(
            "VarFileInfo",
            1,
            &[],
            &[version_block("Translation", 0, &[9, 4, 0xb0, 4], &[])],
        );
        let ver_res = version_block("VS_VERSION_INFO", 0, &fixed, &[strings, vars]);

        for (off, id, tgt) in [
            (0usize, 16u32, 0x8000_0018u32),
            (24, 1, 0x8000_0030),
            (48, 0x409, 80),
        ] {
            pe[RSRC_RAW + off + 14..RSRC_RAW + off + 16].copy_from_slice(&1u16.to_le_bytes());
            pe[RSRC_RAW + off + 16..RSRC_RAW + off + 20].copy_from_slice(&id.to_le_bytes());
            pe[RSRC_RAW + off + 20..RSRC_RAW + off + 24].copy_from_slice(&tgt.to_le_bytes());
        }
        pe[RSRC_RAW + 80..RSRC_RAW + 84].copy_from_slice(&(RSRC_RVA + 96).to_le_bytes());
        pe[RSRC_RAW + 84..RSRC_RAW + 88].copy_from_slice(&(ver_res.len() as u32).to_le_bytes());
        pe[RSRC_RAW + 88..RSRC_RAW + 92].copy_from_slice(&1200u32.to_le_bytes());
        pe[RSRC_RAW + 96..RSRC_RAW + 96 + ver_res.len()].copy_from_slice(&ver_res);
        pe[opt + 112..opt + 116].copy_from_slice(&RSRC_RVA.to_le_bytes());
        pe[opt + 116..opt + 120].copy_from_slice(&((96 + ver_res.len()) as u32).to_le_bytes());
        pe
    }

    #[test]
    fn detects_legacy_vs_modern_sys80_ec_void_dc_single_arg_81_29_two_arg_90_cd_and_mf_movies() {
        // 1.546.7-shaped PE: legacy 80:EC..EF, void 80:DC, 1-arg 81:29, returning 80:3A.
        let pe_legacy = build_synthetic_pe32(SyntheticPeSpec {
            dc_pushes: false,
            s3a_pushes: true,
            ec_mode: 1,
            s81_29_pops: 1,
            s81_80: false,
            s81_8c: false,
            s90_cd_pops: 0,
            s91_mf: false,
        });
        let caps = inspect(&pe_legacy).unwrap().expect("synthetic 1.546 PE");
        assert!(!caps.abi_extensions.sys80_ec);
        assert!(caps.abi_extensions.sys80_ec_legacy);
        assert!(caps.abi_extensions.sys80_dc_void);
        assert!(!caps.abi_extensions.sys80_3a_void);
        assert!(caps.abi_extensions.sys81_29_single_arg);
        assert!(!caps.abi_extensions.sys81_80);
        assert!(!caps.abi_extensions.graph90_cd_two_arg);
        assert!(!caps.abi_extensions.graph91_mf_movie);

        // 1.614.1-shaped PE: no 80:EC..EF, value-returning 80:DC, 2-arg 81:29, 2-arg 90:CD.
        let pe_1614 = build_synthetic_pe32(SyntheticPeSpec {
            dc_pushes: true,
            s3a_pushes: true,
            ec_mode: 0,
            s81_29_pops: 2,
            s81_80: false,
            s81_8c: false,
            s90_cd_pops: 2,
            s91_mf: false,
        });
        let caps = inspect(&pe_1614).unwrap().expect("synthetic 1.614 PE");
        assert!(!caps.abi_extensions.sys80_ec);
        assert!(!caps.abi_extensions.sys80_ec_legacy);
        assert!(!caps.abi_extensions.sys80_dc_void);
        assert!(!caps.abi_extensions.sys81_29_single_arg);
        assert!(caps.abi_extensions.graph90_cd_two_arg);

        // 1.660+/1.667-shaped PE: modern 80:EC..EE (no EF), 81:80, 81:8C..8F, 8-arg 90:CD, 91:F8..FB.
        let pe_1660 = build_synthetic_pe32(SyntheticPeSpec {
            dc_pushes: true,
            s3a_pushes: true,
            ec_mode: 2,
            s81_29_pops: 2,
            s81_80: true,
            s81_8c: true,
            s90_cd_pops: 8,
            s91_mf: true,
        });
        let caps = inspect(&pe_1660).unwrap().expect("synthetic 1.660 PE");
        assert!(caps.abi_extensions.sys80_ec);
        assert!(!caps.abi_extensions.sys80_ec_legacy);
        assert!(!caps.abi_extensions.sys80_dc_void);
        assert!(!caps.abi_extensions.sys81_29_single_arg);
        assert!(caps.abi_extensions.sys81_80);
        assert!(caps.abi_extensions.sys81_8c);
        assert!(!caps.abi_extensions.graph90_cd_two_arg);
        assert!(caps.abi_extensions.graph91_mf_movie);
    }

    #[derive(Clone, Copy)]
    struct SyntheticPe64Spec {
        version: [u16; 4],
        version_text: &'static str,
        compact_slots: bool,
        valid_compact_handlers: bool,
        verified_x64_tables: bool,
        g90_9a_pushes: bool,
    }

    fn build_synthetic_pe64(spec: SyntheticPe64Spec) -> Vec<u8> {
        const IMAGE_BASE: u64 = 0x0000_0001_4000_0000;
        const TEXT_RVA: u32 = 0x1000;
        const DATA_RVA: u32 = 0x3000;
        const RSRC_RVA: u32 = 0x9000;
        const TEXT_RAW: usize = 0x200;
        const DATA_RAW: usize = 0x2200;
        const RSRC_RAW: usize = 0x7200;

        fn align4(v: usize) -> usize {
            (v + 3) & !3
        }
        fn wide(s: &str) -> Vec<u8> {
            s.encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect()
        }
        fn version_block(key: &str, vtype: u16, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
            let name = wide(key);
            let val_off = align4(6 + name.len());
            let child_off = align4(val_off + value.len());
            let total = child_off + children.iter().map(|c| align4(c.len())).sum::<usize>();
            let mut buf = vec![0u8; total];
            buf[0..2].copy_from_slice(&(total as u16).to_le_bytes());
            let vlen = if vtype == 1 { value.len() / 2 } else { value.len() };
            buf[2..4].copy_from_slice(&(vlen as u16).to_le_bytes());
            buf[4..6].copy_from_slice(&vtype.to_le_bytes());
            buf[6..6 + name.len()].copy_from_slice(&name);
            buf[val_off..val_off + value.len()].copy_from_slice(value);
            let mut pos = child_off;
            for c in children {
                buf[pos..pos + c.len()].copy_from_slice(c);
                pos += align4(c.len());
            }
            buf
        }

        let mut pe = vec![0u8; 0x7a00];
        pe[0..2].copy_from_slice(b"MZ");
        pe[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        pe[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes()); // AMD64
        pe[0x86..0x88].copy_from_slice(&3u16.to_le_bytes());
        pe[0x94..0x96].copy_from_slice(&0x00f0u16.to_le_bytes()); // PE32+ optional header size
        pe[0x96..0x98].copy_from_slice(&0x0022u16.to_le_bytes());

        let opt = 0x98usize;
        pe[opt..opt + 2].copy_from_slice(&0x020bu16.to_le_bytes()); // PE32+
        pe[opt + 24..opt + 32].copy_from_slice(&IMAGE_BASE.to_le_bytes());
        for (at, val) in [
            (4, 0x2000u32),
            (8, 0x5000),
            (16, TEXT_RVA),
            (20, TEXT_RVA),
            (32, 0x1000),
            (36, 0x200),
            (56, 0xa000),
            (60, 0x200),
            (108, 16),
        ] {
            pe[opt + at..opt + at + 4].copy_from_slice(&val.to_le_bytes());
        }
        pe[opt + 40..opt + 42].copy_from_slice(&6u16.to_le_bytes());
        pe[opt + 48..opt + 50].copy_from_slice(&6u16.to_le_bytes());
        pe[opt + 68..opt + 70].copy_from_slice(&3u16.to_le_bytes());

        let sections: [(&[u8], u32, u32, u32, u32); 3] = [
            (b".text\0\0\0", TEXT_RVA, TEXT_RAW as u32, 0x2000, 0x6000_0020),
            (b".data\0\0\0", DATA_RVA, DATA_RAW as u32, 0x5000, 0xc000_0040),
            (b".rsrc\0\0\0", RSRC_RVA, RSRC_RAW as u32, 0x0800, 0x4000_0040),
        ];
        for (i, (name, rva, raw, sz, flags)) in sections.into_iter().enumerate() {
            let at = opt + 0xf0 + i * 40;
            pe[at..at + 8].copy_from_slice(name);
            pe[at + 8..at + 12].copy_from_slice(&sz.to_le_bytes());
            pe[at + 12..at + 16].copy_from_slice(&rva.to_le_bytes());
            pe[at + 16..at + 20].copy_from_slice(&sz.to_le_bytes());
            pe[at + 20..at + 24].copy_from_slice(&raw.to_le_bytes());
            pe[at + 36..at + 40].copy_from_slice(&flags.to_le_bytes());
        }

        let va_text = |off: usize| IMAGE_BASE + u64::from(TEXT_RVA) + off as u64;
        let va_data = |off: usize| IMAGE_BASE + u64::from(DATA_RVA) + off as u64;
        let emit_call = |pe: &mut [u8], from_off: usize, target_off: usize| {
            let disp = (target_off as i32) - (from_off as i32 + 5);
            pe[TEXT_RAW + from_off] = 0xe8;
            pe[TEXT_RAW + from_off + 1..TEXT_RAW + from_off + 5]
                .copy_from_slice(&disp.to_le_bytes());
        };
        let set_entry = |pe: &mut [u8], tbl_off: usize, id: usize, fn_off: usize| {
            let p = DATA_RAW + tbl_off + id * 8;
            pe[p..p + 8].copy_from_slice(&va_text(fn_off).to_le_bytes());
        };

        let stub_ret = 0x00;
        let push_int = 0x10;
        let impl_fn = 0x20;
        for off in [stub_ret, push_int, impl_fn] {
            pe[TEXT_RAW + off] = 0xc3;
            pe[TEXT_RAW + off + 1] = 0xcc;
        }
        let bp_00 = 0x40;
        emit_call(&mut pe, bp_00, push_int);
        pe[TEXT_RAW + bp_00 + 5] = 0xc3;
        pe[TEXT_RAW + bp_00 + 6] = 0xcc;

        let bp_04 = 0x60; // modern x64 tag: bts eax, 29
        pe[TEXT_RAW + bp_04..TEXT_RAW + bp_04 + 6]
            .copy_from_slice(&[0x0f, 0xba, 0xe8, 29, 0xc3, 0xcc]);

        let h90_9a = 0x80;
        emit_call(&mut pe, h90_9a, impl_fn);
        if spec.g90_9a_pushes {
            emit_call(&mut pe, h90_9a + 5, push_int);
            pe[TEXT_RAW + h90_9a + 10] = 0xc3;
            pe[TEXT_RAW + h90_9a + 11] = 0xcc;
        } else {
            pe[TEXT_RAW + h90_9a + 5] = 0xc3;
            pe[TEXT_RAW + h90_9a + 6] = 0xcc;
        }

        // Compact fused handler templates
        let packed_mul_fn = 0xa0;
        if spec.valid_compact_handlers {
            // bts eax, 29; and edx, 0x3fff; shr ebp, 14; imul ecx, edi; ret; int3
            let seq = [
                0x0f, 0xba, 0xe8, 0x1d,
                0x81, 0xe2, 0xff, 0x3f, 0x00, 0x00,
                0xc1, 0xed, 0x0e,
                0x0f, 0xaf, 0xcf,
                0xc3, 0xcc,
            ];
            pe[TEXT_RAW + packed_mul_fn..TEXT_RAW + packed_mul_fn + seq.len()]
                .copy_from_slice(&seq);
        } else {
            pe[TEXT_RAW + packed_mul_fn] = 0xc3;
            pe[TEXT_RAW + packed_mul_fn + 1] = 0xcc;
        }

        // Table offsets inside .data (each 256*8 = 0x800 bytes)
        let bp_tbl = 0x0000usize;
        let t7f = 0x0800usize;
        let t81 = 0x1000usize;
        let t90 = 0x1800usize;
        let t91 = 0x2000usize;
        let t92 = 0x2800usize;
        let tb0 = 0x3000usize;
        let td0 = 0x3800usize;

        let mut cursor = 0x100usize;
        let mut emit_group_stub = |pe: &mut [u8], tbl_off: usize| -> usize {
            let start = cursor;
            let disp = (va_data(tbl_off) as i64 - (va_text(start) as i64 + 7)) as i32;
            // lea rdx, [rip + disp]; ret; int3
            pe[TEXT_RAW + start..TEXT_RAW + start + 3].copy_from_slice(&[0x48, 0x8d, 0x15]);
            pe[TEXT_RAW + start + 3..TEXT_RAW + start + 7].copy_from_slice(&disp.to_le_bytes());
            pe[TEXT_RAW + start + 7] = 0xc3;
            pe[TEXT_RAW + start + 8] = 0xcc;
            cursor += 0x10;
            start
        };

        let s7f = emit_group_stub(&mut pe, t7f);
        let s81 = emit_group_stub(&mut pe, t81);
        let s90 = emit_group_stub(&mut pe, t90);
        let s91 = emit_group_stub(&mut pe, t91);
        let s92 = emit_group_stub(&mut pe, t92);
        let sb0 = emit_group_stub(&mut pe, tb0);
        let sd0 = emit_group_stub(&mut pe, td0);

        for id in [
            0, 1, 2, 4, 5, 6, 8, 9, 10, 11, 12, 16, 17, 20, 21, 22, 23, 0x7f, 0x80, 0x81, 0x90,
            0x91, 0x92, 0xa0, 0xb0, 0xc0, 0xd0, 0xff,
        ] {
            let fn_off = match id {
                0 => bp_00,
                4 => bp_04,
                0x7f => s7f,
                0x81 => s81,
                0x90 => s90,
                0x91 => s91,
                0x92 => s92,
                0xb0 => sb0,
                0xd0 => sd0,
                _ => stub_ret,
            };
            set_entry(&mut pe, bp_tbl, id, fn_off);
        }

        if spec.compact_slots {
            for id in [
                0xe2, 0xe8, 0xe9, 0xea, 0xf0, 0xf1, 0xf2, 0xf4, 0xf5, 0xf7, 0xf8, 0xf9, 0xfa, 0xfb,
            ] {
                set_entry(&mut pe, bp_tbl, id, packed_mul_fn);
            }
        }

        if spec.verified_x64_tables {
            for id in [0x00, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x88, 0x89, 0x8a, 0x8b] {
                set_entry(&mut pe, t7f, id, stub_ret);
            }
            for id in [
                0x00, 0x06, 0x20, 0x21, 0x27, 0x34, 0x48, 0x66, 0x67, 0x6c, 0x80, 0x8c, 0x8d,
                0x8e, 0x8f, 0xb8, 0xb9, 0xd8, 0xda,
            ] {
                set_entry(&mut pe, t81, id, stub_ret);
            }
            for id in [0x00, 0x01, 0x02] {
                set_entry(&mut pe, t90, id, stub_ret);
            }
            set_entry(&mut pe, t90, 0x9a, h90_9a);
            for id in [0x04, 0xbc, 0xbd, 0xf8, 0xf9, 0xfa, 0xfb] {
                set_entry(&mut pe, t91, id, stub_ret);
            }
            for id in [0x00, 0x94, 0x95] {
                set_entry(&mut pe, t92, id, stub_ret);
            }
            for id in [
                0x12, 0x1b, 0x1e, 0x1f, 0x2a, 0x60, 0x61, 0x62, 0x63, 0x66, 0x67, 0x68, 0x6a,
                0x6c, 0x6d, 0x6f, 0xc5, 0xc8, 0xcf,
            ] {
                set_entry(&mut pe, tb0, id, stub_ret);
            }
            for id in [0x62, 0x63, 0x71, 0x7b, 0xc0, 0xc1, 0xc2, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8] {
                set_entry(&mut pe, td0, id, stub_ret);
            }
        }

        // RT_VERSION resource with fixed version, InternalName="Ethornell", FileVersion
        let mut fixed = vec![0u8; 52];
        fixed[0..4].copy_from_slice(&0xfeef_04bdu32.to_le_bytes());
        fixed[4..8].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        let ms = (u32::from(spec.version[0]) << 16) | u32::from(spec.version[1]);
        let ls = (u32::from(spec.version[2]) << 16) | u32::from(spec.version[3]);
        fixed[8..12].copy_from_slice(&ms.to_le_bytes());
        fixed[12..16].copy_from_slice(&ls.to_le_bytes());
        fixed[24..28].copy_from_slice(&0x3fu32.to_le_bytes());
        fixed[32..36].copy_from_slice(&0x0004_0004u32.to_le_bytes());
        fixed[36..40].copy_from_slice(&1u32.to_le_bytes());
        let strings = version_block(
            "StringFileInfo",
            1,
            &[],
            &[version_block(
                "040904B0",
                1,
                &[],
                &[
                    version_block("InternalName", 1, &wide("Ethornell"), &[]),
                    version_block("FileVersion", 1, &wide(spec.version_text), &[]),
                ],
            )],
        );
        let vars = version_block(
            "VarFileInfo",
            1,
            &[],
            &[version_block("Translation", 0, &[9, 4, 0xb0, 4], &[])],
        );
        let ver_res = version_block("VS_VERSION_INFO", 0, &fixed, &[strings, vars]);

        for (off, id, tgt) in [
            (0usize, 16u32, 0x8000_0018u32),
            (24, 1, 0x8000_0030),
            (48, 0x409, 80),
        ] {
            pe[RSRC_RAW + off + 14..RSRC_RAW + off + 16].copy_from_slice(&1u16.to_le_bytes());
            pe[RSRC_RAW + off + 16..RSRC_RAW + off + 20].copy_from_slice(&id.to_le_bytes());
            pe[RSRC_RAW + off + 20..RSRC_RAW + off + 24].copy_from_slice(&tgt.to_le_bytes());
        }
        pe[RSRC_RAW + 80..RSRC_RAW + 84].copy_from_slice(&(RSRC_RVA + 96).to_le_bytes());
        pe[RSRC_RAW + 84..RSRC_RAW + 88].copy_from_slice(&(ver_res.len() as u32).to_le_bytes());
        pe[RSRC_RAW + 88..RSRC_RAW + 92].copy_from_slice(&1200u32.to_le_bytes());
        pe[RSRC_RAW + 96..RSRC_RAW + 96 + ver_res.len()].copy_from_slice(&ver_res);
        // PE32+ DataDirectory[2] (RESOURCE) is at opt + 112 + 2*8 = opt + 128
        pe[opt + 128..opt + 132].copy_from_slice(&RSRC_RVA.to_le_bytes());
        pe[opt + 132..opt + 136].copy_from_slice(&((96 + ver_res.len()) as u32).to_le_bytes());
        pe
    }

    #[test]
    fn structurally_verifies_x64_modern_fused_compact_and_precompact_builds() {
        // 1.686.2 compact fused build with verified tables and handlers.
        let pe_1686_2 = build_synthetic_pe64(SyntheticPe64Spec {
            version: [1, 686, 2, 0],
            version_text: "Version : 1.686.2 - Compatibility : 1.72",
            compact_slots: true,
            valid_compact_handlers: true,
            verified_x64_tables: true,
            g90_9a_pushes: true,
        });
        let caps = inspect(&pe_1686_2).unwrap().expect("1.686.2 PE64");
        assert!(caps.modern_tags);
        assert!(caps.fused_bp);

        // Unlisted x64 compact build (1.688.0) succeeds when structurally verified.
        let pe_1688_ok = build_synthetic_pe64(SyntheticPe64Spec {
            version: [1, 688, 0, 0],
            version_text: "Version : 1.688.0 - Compatibility : 1.72",
            compact_slots: true,
            valid_compact_handlers: true,
            verified_x64_tables: true,
            g90_9a_pushes: true,
        });
        let caps = inspect(&pe_1688_ok).unwrap().expect("1.688.0 verified PE64");
        assert!(caps.fused_bp);

        // Unlisted x64 compact build fails when compact handlers or tables diverge.
        let pe_1688_bad_handlers = build_synthetic_pe64(SyntheticPe64Spec {
            version: [1, 688, 0, 0],
            version_text: "Version : 1.688.0 - Compatibility : 1.72",
            compact_slots: true,
            valid_compact_handlers: false,
            verified_x64_tables: true,
            g90_9a_pushes: true,
        });
        assert!(inspect(&pe_1688_bad_handlers).is_err());

        let pe_1688_void_90_9a = build_synthetic_pe64(SyntheticPe64Spec {
            version: [1, 688, 0, 0],
            version_text: "Version : 1.688.0 - Compatibility : 1.72",
            compact_slots: true,
            valid_compact_handlers: true,
            verified_x64_tables: true,
            g90_9a_pushes: false,
        });
        assert!(inspect(&pe_1688_void_90_9a).is_err());

        // 1.683.4 pre-compact x64 build with verified ModernFused syscall tables.
        let pe_1683_4 = build_synthetic_pe64(SyntheticPe64Spec {
            version: [1, 683, 4, 0],
            version_text: "Version : 1.683.4 - Compatibility : 1.72",
            compact_slots: false,
            valid_compact_handlers: false,
            verified_x64_tables: true,
            g90_9a_pushes: true,
        });
        let caps = inspect(&pe_1683_4).unwrap().expect("1.683.4 PE64");
        assert!(caps.modern_tags);
        assert!(caps.fused_bp);

        // Older x64 Modern build without ModernFused syscall tables stays Modern.
        let pe_older_modern = build_synthetic_pe64(SyntheticPe64Spec {
            version: [1, 680, 0, 0],
            version_text: "Version : 1.680.0 - Compatibility : 1.72",
            compact_slots: false,
            valid_compact_handlers: false,
            verified_x64_tables: false,
            g90_9a_pushes: false,
        });
        let caps = inspect(&pe_older_modern).unwrap().expect("older Modern PE64");
        assert!(caps.modern_tags);
        assert!(!caps.fused_bp);
    }
}
