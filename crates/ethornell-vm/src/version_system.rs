//! BGI 1.653 / 1.687 system-table extensions. Native buffers remain guest
//! memory; strings are converted without exposing host pointers.
use crate::*;
use encoding_rs::{BIG5, Encoding, GBK, SHIFT_JIS, UTF_8};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct GuestStringBytes {
    pub bytes: Vec<u8>,
    pub encoding: Option<&'static Encoding>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CharacterEncoding {
    Ascii,
    Utf8,
    Legacy(&'static Encoding),
}

impl GuestStringBytes {
    pub(super) fn character_encoding(
        &self,
        limit: Option<usize>,
        system: &'static Encoding,
    ) -> CharacterEncoding {
        match self.encoding {
            Some(encoding) if encoding == UTF_8 => {
                if std::str::from_utf8(&self.bytes).is_ok() {
                    CharacterEncoding::Utf8
                } else {
                    CharacterEncoding::Legacy(system)
                }
            }
            Some(encoding) => CharacterEncoding::Legacy(encoding),
            None => match limit.map_or(0, |limit| encoding_kind(&self.bytes, limit)) {
                1 => CharacterEncoding::Utf8,
                i32::MIN => CharacterEncoding::Ascii,
                _ if system == UTF_8 => CharacterEncoding::Utf8,
                _ => CharacterEncoding::Legacy(system),
            },
        }
    }

    pub(super) fn decode(&self, limit: usize, system: &'static Encoding) -> String {
        self.decode_with_tunnel(limit, system, None)
    }

    pub(super) fn decode_with_tunnel(
        &self,
        limit: usize,
        system: &'static Encoding,
        sjis_tunnel: Option<&ethornell_script::sjis_tunnel::SjisTunnelTable>,
    ) -> String {
        let encoding = self.character_encoding(Some(limit), system).encoding();
        if encoding == SHIFT_JIS {
            if let Some(tunnel) = sjis_tunnel {
                return tunnel.decode(&self.bytes);
            }
        }
        encoding
            .decode_without_bom_handling(&self.bytes)
            .0
            .into_owned()
    }

    pub(super) fn matching_bytes(
        &self,
        target: CharacterEncoding,
        limit: usize,
        system: &'static Encoding,
    ) -> Option<Cow<'_, [u8]>> {
        let source = self.character_encoding(Some(limit), system);
        if source == target || source == CharacterEncoding::Ascii {
            return Some(Cow::Borrowed(&self.bytes));
        }
        let text = source.encoding().decode_without_bom_handling(&self.bytes).0;
        let (encoded, _, errors) = target.encoding().encode(&text);
        (!errors).then(|| Cow::Owned(encoded.into_owned()))
    }
}

impl CharacterEncoding {
    pub(super) fn encoding(self) -> &'static Encoding {
        match self {
            Self::Ascii | Self::Utf8 => UTF_8,
            Self::Legacy(encoding) => encoding,
        }
    }

    fn kind(self, bytes: &[u8]) -> i32 {
        if bytes.is_ascii() {
            i32::MIN
        } else if self == Self::Utf8 {
            1
        } else {
            0
        }
    }
}


/// 49E690 / 1400F94B0: a bounded, deliberately non-strict UTF-8 probe.
/// ASCII is ambiguous (80000000); a non-UTF-8 prefix selects CP932 (0).
/// The original stops after three/six multi-byte sequences, even if a later
/// suffix would be invalid. This is not Rust's whole-buffer UTF-8 validation.
pub(super) fn encoding_kind(bytes: &[u8], limit: usize) -> i32 {
    let (mut at, mut count) = (0, 0);
    while let Some(&byte) = bytes.get(at).filter(|&&b| b != 0) {
        if byte < 0x80 {
            at += 1;
            continue;
        }
        if byte < 0xc2 {
            return 0;
        }
        let width = byte.leading_ones() as usize;
        if width < 2
            || bytes
                .get(at + 1..at + width)
                .is_none_or(|tail| tail.iter().any(|b| b & 0xc0 != 0x80))
        {
            return 0;
        }
        count += 1;
        if count >= limit {
            return 1;
        }
        at += width;
    }
    if count == 0 { i32::MIN } else { 1 }
}

/// WideCharToMultiByte uses the default '?' byte for unmappable characters.
pub(super) fn encode_text<'a>(text: &'a str, encoding: &'static Encoding) -> Cow<'a, [u8]> {
    let (encoded, _, errors) = encoding.encode(text);
    if !errors {
        return encoded;
    }
    let mut output = Vec::new();
    for ch in text.chars() {
        let mut buffer = [0; 4];
        let (bytes, _, error) = encoding.encode(ch.encode_utf8(&mut buffer));
        if error {
            output.push(b'?');
        } else {
            output.extend_from_slice(&bytes);
        }
    }
    Cow::Owned(output)
}

pub(super) fn encode_cp932(text: &str) -> Vec<u8> {
    encode_text(text, SHIFT_JIS).into_owned()
}

/// 4F4640 encodes the original unsigned delimiter, including the older
/// five/six-byte UTF-8 forms. Rust char rejects those native input values.
pub(super) fn encode_utf8_codepoint(value: u32) -> Vec<u8> {
    let width = match value {
        0..=0x7f => return vec![value as u8],
        0x80..=0x7ff => 2,
        0x800..=0xffff => 3,
        0x10000..=0x1fffff => 4,
        0x200000..=0x3ffffff => 5,
        0x4000000..=0x7fffffff => 6,
        _ => return Vec::new(),
    };
    let mut bytes = vec![(0xffu8 << (8 - width)) | (value >> (6 * (width - 1))) as u8];
    for shift in (0..width - 1).rev() {
        bytes.push(0x80 | ((value >> (6 * shift)) & 0x3f) as u8);
    }
    bytes
}

fn utf8_character(bytes: &[u8]) -> VmResult<(u32, usize)> {
    let first = bytes.first().copied().unwrap_or(0);
    if first < 0x80 {
        return Ok((u32::from(first), 1));
    }
    let width = first.leading_ones() as usize;
    // Native 49FF50 never raises a VM error on truncated or mixed-encoding
    // bytes after encoding_kind's bounded 3/6-character prefix probe. Consume
    // one raw byte on malformed sequences so scans stay bounded and progress.
    if !(2..=6).contains(&width)
        || bytes
            .get(1..width)
            .is_none_or(|tail| tail.iter().any(|b| b & 0xc0 != 0x80))
    {
        return Ok((u32::from(first), 1));
    }
    let mut value = u32::from(first & ((1 << (7 - width)) - 1));
    for &byte in &bytes[1..width] {
        value = (value << 6) | u32::from(byte & 0x3f);
    }
    Ok((value, width))
}

/// 49EE40 / 1400F61C0: consumed byte count, native character value and
/// full-cell flag. UTF-8 also accepts the target's CESU-8 surrogate pairs.
pub(super) fn character_info(bytes: &[u8], kind: CharacterEncoding) -> VmResult<(usize, u32, bool)> {
    let first = bytes.first().copied().unwrap_or(0);
    match kind {
        CharacterEncoding::Utf8 => {
            let (mut value, mut width) = utf8_character(bytes)?;
            if (0xd800..=0xdbff).contains(&value) && width < bytes.len() {
                let (low, tail) = utf8_character(&bytes[width..])?;
                if (0xdc00..=0xdfff).contains(&low) {
                    value = 0x10000 + ((value - 0xd800) << 10) + low - 0xdc00;
                    width += tail;
                }
            }
            Ok((width, value, value.wrapping_sub(128) <= 0xfee0 || value >= 0xffa0))
        }
        CharacterEncoding::Ascii => Ok((1, u32::from(first), false)),
        CharacterEncoding::Legacy(encoding) => {
            let double = is_legacy_lead(first, encoding)
                && if encoding == GBK {
                    bytes
                        .get(1)
                        .is_some_and(|&trail| (0x40..=0xfe).contains(&trail) && trail != 0x7f)
                } else if encoding == BIG5 {
                    bytes.get(1).is_some_and(|&trail| {
                        (0x40..=0x7e).contains(&trail) || (0xa1..=0xfe).contains(&trail)
                    })
                } else {
                    true
                };
            let value = if double {
                (u32::from(first) << 8) | u32::from(bytes.get(1).copied().unwrap_or(0))
            } else {
                u32::from(first)
            };
            Ok((if double { 2 } else { 1 }, value, double))
        }
    }
}

pub(super) fn is_legacy_lead(byte: u8, encoding: &'static Encoding) -> bool {
    if encoding == GBK || encoding == BIG5 {
        (0x81..=0xfe).contains(&byte)
    } else {
        // The native CP932 lead test includes FF, but excludes FD/FE.
        byte.wrapping_add(96) > 0x3f && byte > 0x80 && !matches!(byte, 0xfd | 0xfe)
    }
}

pub(super) fn character_delimiter(bytes: &[u8], value: u32, kind: CharacterEncoding) -> bool {
    match kind {
        CharacterEncoding::Legacy(encoding) if encoding == SHIFT_JIS => {
            is_sjis_delimiter(value as u16)
        }
        CharacterEncoding::Legacy(encoding) => encoding
            .decode_without_bom_handling(bytes)
            .0
            .chars()
            .next()
            .is_some_and(|ch| unicode_delimiter(ch as u32)),
        _ => unicode_delimiter(value),
    }
}

pub(super) fn unicode_delimiter(value: u32) -> bool {
    // The UTF-16 delimiter table referenced by 140068D70.
    ",.､｡:;?!ﾞﾟ･、。，．：；？！゛゜‐]})）〕］｝〉》」』】‘“".chars().any(|ch| ch as u32 == value)
}

/// 49EF90 / 1400F5E20 compares native characters and returns a BYTE
/// offset. It resets after a mismatch without retrying an overlapping start.
pub(super) fn find_native_string(haystack: &[u8], needle: &[u8], kind: CharacterEncoding) -> VmResult<Option<usize>> {
    // The original multibyte helper reads an uninitialized item for an empty
    // needle. Define the portable result consistently with its ASCII strstr.
    if needle.is_empty() { return Ok(Some(0)); }
    if kind == CharacterEncoding::Ascii {
        return Ok(haystack.windows(needle.len()).position(|part| part == needle));
    }
    let mut characters = Vec::new();
    let mut at = 0;
    while at < needle.len() {
        let (width, value, _) = character_info(&needle[at..], kind)?;
        characters.push(value);
        at += width;
    }
    let (mut at, mut matched, mut start) = (0, 0, 0);
    while at < haystack.len() {
        let (width, value, _) = character_info(&haystack[at..], kind)?;
        if value == characters[matched] {
            if matched == 0 { start = at; }
            matched += 1;
            if matched == characters.len() { return Ok(Some(start)); }
        } else { matched = 0; }
        at += width;
    }
    Ok(None)
}

pub(super) fn replace_native_string(
    haystack: &[u8],
    needle: &[u8],
    replacement: &[u8],
    kind: CharacterEncoding,
) -> VmResult<(Vec<u8>, i32)> {
    // The native empty-needle replacement loop never advances.
    if needle.is_empty() {
        return Ok((haystack.to_vec(), 0));
    }
    let (mut output, mut rest, mut count) = (Vec::new(), haystack, 0);
    while let Some(at) = find_native_string(rest, needle, kind)? {
        output.extend_from_slice(&rest[..at]);
        output.extend_from_slice(replacement);
        rest = rest.get(at + needle.len()..).ok_or_else(|| VmError::Runtime("native replacement span exceeds source".into()))?;
        count += 1;
    }
    output.extend_from_slice(rest);
    Ok((output, count))
}

impl Vm {
    /// Deterministic portable 32-bit machine identity matching BGI 1.546..1.588
    /// `0x80:0xEE` (`sub_426560`) bit layout without leaking host OS usernames
    /// or hostnames to guest scripts.
    const PORTABLE_LEGACY_MACHINE_ID: u32 = 0x8000_7563;

    /// Legacy BGI (`<= 1.588.3`) `0x80:0xEC..0xEF` comap.dat & machine-ID
    /// handlers (`sub_426900`, `sub_426960`, `sub_426560`, `sub_4266F0`),
    /// distinct from BGI `1.636+` DLL extensions (`0x80:0xEC..0xEE`).
    fn execute_legacy_sys80_registration<A: SysApi>(
        &mut self,
        api: &mut A,
        id: u16,
    ) -> VmResult<Value> {
        let value = match id {
            0xec => {
                // sub_426870: check 0x404-byte comap.dat header magic 0x21A0BB7F
                // and verify `words[1 + idx] ^ mask == machine_id` without
                // spawning external Windows helpers (`reg.exe`).
                let valid = api
                    .read_user_file_bytes("comap.dat")
                    .or_else(|| api.load_file_bytes("", "comap.dat"))
                    .is_some_and(|bytes| {
                        if bytes.len() < 0x404 {
                            return false;
                        }
                        let magic = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
                        if magic != 0x21a0_bb7f {
                            return false;
                        }
                        let mask = u32::from_le_bytes(bytes[0x100..0x104].try_into().unwrap());
                        let index = u32::from_le_bytes(bytes[0x128..0x12c].try_into().unwrap()) as usize;
                        let Some(offset) = index.checked_mul(4).and_then(|o| o.checked_add(4)) else {
                            return false;
                        };
                        let Some(slot) = bytes.get(offset..offset + 4) else {
                            return false;
                        };
                        let stored = u32::from_le_bytes(slot.try_into().unwrap());
                        (stored ^ mask) == Self::PORTABLE_LEGACY_MACHINE_ID
                    });
                i32::from(valid)
            }
            0xed => {
                // sub_426960: read up to 0x404 bytes of comap.dat into output pointer.
                let destination = self.pop_ptr()?;
                if let Some(bytes) = api
                    .read_user_file_bytes("comap.dat")
                    .or_else(|| api.load_file_bytes("", "comap.dat"))
                {
                    let len = bytes.len().min(0x404);
                    if destination != 0 && len > 0 {
                        let range = self.resolve_write_range(destination, len)?;
                        self.memory[range].copy_from_slice(&bytes[..len]);
                        self.clear_shadow_values(destination, len);
                    }
                    1
                } else {
                    0
                }
            }
            0xee => {
                // sub_426560: 0-arg deterministic 32-bit machine fingerprint.
                Self::PORTABLE_LEGACY_MACHINE_ID as i32
            }
            0xef => {
                // sub_4266F0: 1-arg `machine_fingerprint ^ key`.
                let key = self.pop_int()? as u32;
                (Self::PORTABLE_LEGACY_MACHINE_ID ^ key) as i32
            }
            _ => unreachable!(),
        };
        Ok(Value::Int(value))
    }

    pub(super) fn try_version_system<A: SysApi>(
        &mut self,
        api: &mut A,
        group: u8,
        id: u16,
    ) -> VmResult<Option<Value>> {
        if group == 0x80 && matches!(id, 0xec..=0xef) && self.native_abi_extensions.sys80_ec_legacy {
            return Ok(Some(self.execute_legacy_sys80_registration(api, id)?));
        }
        if (self.native_abi_profile == NativeAbiProfile::HaremKingdom
            || self.native_abi_extensions.sys81_b8)
            && (group, id) == (0x81, 0xb8)
        {
            // BGI 1.636.1 492C20 / 1.656.3 4971F0 reads six operands and returns the first matching index.
            return Ok(Some(Value::Int(self.search_native_records(false)?)));
        }
        let legacy_conversion = group == 0x81 && id == 0x21
            && matches!(self.native_abi_profile, NativeAbiProfile::HoukagoFd | NativeAbiProfile::Modern);
        let extension_dispatch = match (group, id) {
            (0x80, 0x03) => self.native_abi_extensions.sys80_03,
            (0x80, 0xec..=0xee) => self.native_abi_extensions.sys80_ec,
            (0x81, 0x20 | 0x21 | 0x27 | 0xd8 | 0xda) => self.native_abi_extensions.sys81_sentences,
            (0x81, 0x34) => self.native_abi_extensions.sys81_34,
            (0x81, 0x66 | 0x67 | 0x6c) => self.native_abi_extensions.sys81_window_geometry,
            (0x81, 0x80) => self.native_abi_extensions.sys81_80,
            (0x81, 0x8c..=0x8f) => self.native_abi_extensions.sys81_8c,
            _ => false,
        };
        if !legacy_conversion
            && !extension_dispatch
            && !matches!(
                self.native_abi_profile,
                NativeAbiProfile::Anipani | NativeAbiProfile::ModernFused
            )
        {
            return Ok(None);
        }
        let modern = self.native_abi_profile == NativeAbiProfile::ModernFused;
        let probe_limit = if modern { 6 } else { 3 };
        Ok(Some(match (group, id) {
            (0x80, 0xec..=0xee) => self.execute_native_extension(api,id)?,
            (0x81, 0xb8|0xb9) => Value::Int(self.search_native_records(id == 0xb9)?),
            (0x81, 0x34) if modern || self.native_abi_extensions.sys81_34 => {
                // EC050 -> DCProcExamineHealthOfFile. The null archive is 9;
                // an absent file is 1, before installing the native procedure.
                let file=self.pop_string_lossy()?;
                let archive=self.pop_value()?;
                if matches!(archive,Value::None|Value::Int(0)|Value::Ptr(0)) {Value::Int(9)} else {
                    let archive=self.value_as_string_lossy(archive)?;
                    if !api.file_exists(&archive,&file) {Value::Int(1)} else {
                        let bytes=api.read_archive_entry_raw(&archive,&file)
                            .or_else(||api.read_disk_file(&crate::join_native_path(&archive,&file)))
                            .or_else(||api.load_file_bytes(&archive,&file));
                        let expected=self.system81_shared.lock().expect("system81 state poisoned").resource_checksums
                            .get(&(native_checksum_key(&archive),native_checksum_key(&file))).copied();
                        let status=match (bytes,expected) {
                            (None,_)=>3,(_,None)=>10,
                            (Some(bytes),Some(expected))=>if crate::native_file_hash(&bytes)==expected {0} else {11},
                        };
                        self.install_host_completed_procedure(crate::NativeOpcode {group,id},crate::native_call::NativeProcedureCompletion {
                            class:crate::native_call::NativeProcedureClass::ExamineHealthOfFile,status,outputs:[status,0],output_count:1,
                        },false);
                        Value::None
                    }
                }
            }
            (0x81, 0x66) if modern || self.native_abi_extensions.sys81_window_geometry => {
                // B6880 / B68F0: WS_SIZEBOX is the only differing style bit.
                let enabled=self.pop_int()?!=0;api.configure_window_resizable(enabled);Value::None
            }
            (0x81, 0x67) if modern || self.native_abi_extensions.sys81_window_geometry => {
                let output=self.pop_ptr()?;
                let token=api.portable_window_identity();
                self.resolve_write_range(output,8)?;
                self.write_int(output,2,token as u32)?;
                self.write_int(output.wrapping_add(4),2,(token>>32) as u32)?;Value::None
            }
            (0x81, 0x6c) if modern || self.native_abi_extensions.sys81_window_geometry => {
                // FFF60 validates the ratio, then updates the output client size.
                let height=self.pop_int()?;let width=self.pop_int()?;
                let (native_width,native_height)=api.runtime_screen_dimensions();
                let (width,height)=if width<=0||height<=0 {(native_width,native_height)} else {(width,height)};
                let valid=width>0&&height>0&&native_width>0&&native_height>0
                    && ((native_height as f32/native_width as f32)-(height as f32/width as f32)).abs()<=0.001;
                Value::Int(i32::from(valid&&api.configure_presentation_size(width,height)))
            }
            (0x81, 0x80) => {
                let path = self.pop_string_lossy()?;
                let user_size = self.pop_ptr()?;
                let user = self.pop_ptr()?;
                let config_size = self.pop_ptr()?;
                let config = self.pop_ptr()?;
                Value::Int(i32::from(self.restore_gdb_buffers(api, config, config_size, user, user_size, &path)?))
            }
            (0x81, 0x8c..=0x8f) if modern || self.native_abi_extensions.sys81_8c => {
                // 1400F7080..F70B0 are original unconditional 80000004
                // failure routines. EB480..EB600 map that status to 1.
                if matches!(id,0x8c|0x8e) { self.pop_int()?; } else { self.pop_ptr()?; }
                self.pop_ptr()?;
                Value::Int(1)
            }
            (0x80, 0x9f) => {
                let mode = self.pop_int()? as u32;
                let handle = self.pop_int()? as u32;
                Value::Int(self.sys_indexed_record_mode(handle, mode))
            }
            (0x80, 0x03) => {
                // 496B40 / 1400ED920, latest frame first, up to 600 DWORDs.
                let count = self.pop_int()? as u32;
                let output = self.pop_ptr()?;
                if !(1..=600).contains(&count) {
                    Value::Int(0)
                } else {
                    let values = api.native_frame_history(count as usize).ok_or_else(|| {
                        VmError::Runtime("host frame history is unavailable".into())
                    })?;
                    if values.len() != count as usize {
                        return Err(VmError::Runtime("invalid host frame history length".into()));
                    }
                    self.resolve_write_range(output, values.len() * 4)?;
                    for (i, value) in values.into_iter().enumerate() {
                        self.write_int(output.wrapping_add(i as u32 * 4), 2, value as u32)?;
                    }
                    Value::Int(1)
                }
            }
            (0x81, 0x06) if modern => {
                // 1400ECD10: rand_s, independent of the CRT rand stream.
                let bound = self.pop_int()?;
                if bound == 0 {
                    Value::Int(0)
                } else {
                    let random = api.secure_random_u32()?;
                    let result = (random % bound.unsigned_abs()) as i32;
                    Value::Int(if bound < 0 {
                        result.wrapping_neg()
                    } else {
                        result
                    })
                }
            }
            (0x81, 0x20) => {
                // 494DD0 returns success; 1400EC6F0 returns the payload
                // length and additionally accepts UTF-16 (mode 2).
                let mode = self.pop_int()?;
                let source_val = self.pop_value()?;
                let source_prov = self.resolve_value_string_provenance(&source_val);
                let source = self.guest_string_value(source_val)?;
                let output = self.pop_ptr()?;
                if !matches!(mode, -1..=1) && !(modern && mode == 2) {
                    Value::Int(0)
                } else {
                    let text = source.decode_with_tunnel(
                        probe_limit,
                        self.system_encoding(),
                        self.sjis_tunnel(),
                    );
                    let target = match mode {
                        2 => None,
                        1 => Some(UTF_8),
                        -1 if self.native_utf8_enabled() => Some(UTF_8),
                        _ => Some(source.encoding.filter(|&encoding| encoding != UTF_8)
                            .unwrap_or(self.system_encoding())),
                    };
                    let (bytes, length) = if let Some(target) = target {
                        let kind = source.character_encoding(Some(probe_limit), self.system_encoding());
                        let mut encoded = if kind == CharacterEncoding::Ascii || kind.encoding() == target {
                            source.bytes
                        } else {
                            self.encode_text_with_encoding(&text, target).into_owned()
                        };
                        let length = encoded.len();
                        encoded.push(0);
                        (encoded, length)
                    } else {
                        let words: Vec<u16> = text.encode_utf16().collect();
                        let length = words.len();
                        let bytes = words
                            .into_iter()
                            .chain([0])
                            .flat_map(u16::to_le_bytes)
                            .collect();
                        (bytes, length)
                    };
                    if output != 0 {
                        let range = self.resolve_write_range(output, bytes.len())?;
                        self.memory[range].copy_from_slice(&bytes);
                        self.clear_shadow_values(output, bytes.len());
                        if let Some(encoding) = target
                            && (source.encoding.is_some() || encoding == UTF_8)
                        {
                            self.remember_guest_string(output, bytes.len(), encoding);
                        }
                        if target.is_some()
                            && let Some(prov) = source_prov
                        {
                            self.remember_guest_string_source(output, bytes.len(), prov);
                        }
                    }
                    Value::Int(if modern { length as i32 } else { 1 })
                }
            }
            (0x81, 0x21) => {
                // 494E20 -> 49ECC0 / 1400EC6B0 -> F7D30 explicitly converts legacy text to UTF-8.
                // Localized UTF-8 overlays pass already-UTF-8 BCS strings through `0x00F9` ->
                // `scrctrl._bp` -> `81:21`; avoid double-decoding valid UTF-8 bytes as CP932.
                let source_val = self.pop_value()?;
                let source_prov = self.resolve_value_string_provenance(&source_val);
                let source = self.guest_string_value(source_val)?;
                let output = self.pop_ptr()?;
                let encoding = match source.encoding {
                    Some(enc) if enc == UTF_8 && std::str::from_utf8(&source.bytes).is_err() => {
                        self.system_encoding()
                    }
                    Some(enc) => enc,
                    None if (self.scenario_encoding() == UTF_8 || self.native_utf8_enabled())
                        && !source.bytes.is_ascii()
                        && std::str::from_utf8(&source.bytes).is_ok() =>
                    {
                        UTF_8
                    }
                    None => self.system_encoding(),
                };
                let text = self.decode_bytes_with_encoding(&source.bytes, encoding);
                if output != 0 {
                    self.write_version_utf8(output, &text)?;
                    if let Some(prov) = source_prov {
                        self.remember_guest_string_source(output, text.len() + 1, prov);
                    }
                }
                Value::None
            }
            (0x81, 0x27) => {
                let source = self.pop_guest_string()?;
                Value::Int(if source.encoding.is_some() {
                    source.character_encoding(Some(probe_limit), self.system_encoding()).kind(&source.bytes)
                } else {
                    encoding_kind(&source.bytes, probe_limit)
                })
            }
            (0x81, 0xd8) => {
                // 4A2EF0 / 1400FDAD0: registration replaces named groups,
                // retaining other groups. Null clears, regardless of length.
                let length = self.pop_int()?;
                let input = self.pop_ptr()?;
                if input == 0 {
                    self.system81_shared
                        .lock()
                        .expect("system81 state poisoned")
                        .sentence_table = Default::default();
                    Value::Int(1)
                } else if length < 0 || !sentence_table::SentenceTable::valid_size(length as usize)
                {
                    Value::Int(0)
                } else {
                    let range = self.resolve_range(input, length as usize)?;
                    // Unlike the original unchecked strlen walks, a malformed
                    // buffer cannot publish partially parsed guest memory.
                    if let Some(table) =
                        sentence_table::SentenceTable::parse_native(&self.memory[range])
                    {
                        self.system81_shared
                            .lock()
                            .expect("system81 state poisoned")
                            .sentence_table
                            .merge(table);
                        Value::Int(1)
                    } else {
                        Value::Int(0)
                    }
                }
            }
            (0x81, 0xda) => {
                // 4A3100 / 1400FDA40 normalize both lookup keys to UTF-8.
                let key_val = self.pop_value()?;
                let key_prov = self.resolve_value_string_provenance(&key_val);
                let key = self
                    .guest_string_value(key_val)?
                    .decode(probe_limit, self.system_encoding());
                let group = self.pop_guest_string()?.decode(probe_limit, self.system_encoding());
                let output = self.pop_ptr()?;
                let text = self
                    .system81_shared
                    .lock()
                    .expect("system81 state poisoned")
                    .sentence_table
                    .get(&group, &key)
                    .map(str::to_owned);
                if let Some(text) = text {
                    let prov = key_prov.or_else(|| {
                        (!group.is_empty() && !key.is_empty()).then(|| crate::TextSource {
                            script: Arc::from(group.as_str()),
                            explicit_id: Some(Arc::from(key.as_str())),
                            string_offset: key.parse::<u32>().ok(),
                            relative_offset: None,
                            opcode_ip: None,
                        })
                    });
                    tracing::debug!(
                        group = group.as_str(),
                        key = key.as_str(),
                        output = format_args!("0x{output:08X}"),
                        ?prov,
                        "Sys81_DA_SentenceLookup"
                    );
                    if output != 0 {
                        self.write_version_utf8(output, &text)?;
                        if let Some(prov) = prov {
                            self.remember_guest_string_source(output, text.len() + 1, prov);
                        }
                    }
                    Value::Int(text.len() as i32)
                } else {
                    Value::Int(0)
                }
            }
            _ => return Ok(None),
        }))
    }

    fn write_version_utf8(&mut self, output: u32, text: &str) -> VmResult<()> {
        self.write_guest_string(output, &GuestStringBytes {
            bytes: text.as_bytes().to_vec(),
            encoding: Some(UTF_8),
        })?;
        self.mem_values.insert(self.value_key(output), Value::Str(text.to_owned()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Host;
    impl SysApi for Host {
        fn call_sys(&mut self, _: &mut NativeCallFrame) -> VmResult<Value> {
            unreachable!()
        }
        fn native_frame_history(&self, n: usize) -> Option<Vec<i32>> {
            Some(
                [17, 16, 15]
                    .into_iter()
                    .chain(std::iter::repeat(0))
                    .take(n)
                    .collect(),
            )
        }
        fn secure_random_u32(&mut self) -> VmResult<u32> {
            Ok(0x8000_0001)
        }
    }
    impl GraphApi for Host {
        fn call_graph(&mut self, _: &mut NativeCallFrame) -> VmResult<Value> {
            unreachable!()
        }
    }
    impl SoundApi for Host {
        fn call_sound(&mut self, _: &mut NativeCallFrame) -> VmResult<Value> {
            unreachable!()
        }
    }
    fn call(vm: &mut Vm, id: u16, args: Vec<Value>) -> Value {
        vm.stack = args;
        vm.try_builtin_sys_with_api(&mut Host, 0x81, id)
            .unwrap()
            .unwrap()
    }
    #[test]
    fn pre_fused_conversion_has_a_two_argument_zero_result_contract() {
        for profile in [NativeAbiProfile::HoukagoFd, NativeAbiProfile::Modern] {
            let mut vm = Vm::new();
            vm.set_native_abi_profile(profile);
            let opcode = NativeOpcode { group: 0x81, id: 0x21 };
            assert!(vm.effective_strict_support(opcode));
            assert_eq!(vm.effective_arg_count(0x81, 0x21), Some(2));
            assert_eq!(vm.effective_output_count(0x81, 0x21), 0);
            let bytes = encoding_rs::SHIFT_JIS.encode("ＭＳ ゴシック").0.into_owned();
            for (offset, byte) in bytes.into_iter().chain([0]).enumerate() {
                vm.write_int(256 + offset as u32, 0, u32::from(byte)).unwrap();
            }
            vm.stack = vec![Value::Int(77), Value::Ptr(512), Value::Ptr(256)];
            assert_eq!(vm.try_builtin_sys_with_api(&mut Host, 0x81, 0x21).unwrap(), Some(Value::None));
            assert_eq!(vm.stack, [Value::Int(77)]);
            assert_eq!(vm.read_c_string_bytes(512).unwrap(), "ＭＳ ゴシック".as_bytes());
        }
    }
    #[test]
    fn version_system_encoding_probe_conversion_and_versioned_results() {
        assert_eq!(encoding_kind(b"ASCII", 3), i32::MIN);
        assert_eq!(encoding_kind(&[0x82, 0xa0], 3), 0);
        let mut prefix = "日本語".as_bytes().to_vec();
        prefix.push(0xff);
        assert_eq!(encoding_kind(&prefix, 3), 1);
        assert_eq!(encoding_kind(&prefix, 6), 0);
        assert_eq!(encode_text("😀", SHIFT_JIS).as_ref(), b"?");
        let mut vm = Vm::new();
        vm.set_native_abi_profile(NativeAbiProfile::ModernFused);
        let bytes = encoding_rs::SHIFT_JIS.encode("日本").0.into_owned();
        for (i, b) in bytes.iter().chain([0].iter()).enumerate() {
            vm.write_int(256 + i as u32, 0, *b as u32).unwrap();
        }
        assert_eq!(
            call(
                &mut vm,
                0x20,
                vec![Value::Ptr(300), Value::Ptr(256), Value::Int(1)]
            ),
            Value::Int(6)
        );
        assert_eq!(
            vm.memory[vm.resolve_range(300, 7).unwrap()],
            *"日本\0".as_bytes()
        );
        assert_eq!(
            call(
                &mut vm,
                0x20,
                vec![Value::Int(0), Value::Ptr(256), Value::Int(2)]
            ),
            Value::Int(2)
        );
        assert_eq!(
            call(
                &mut vm,
                0x20,
                vec![Value::Ptr(320), Value::Ptr(256), Value::Int(2)]
            ),
            Value::Int(2)
        );
        assert_eq!(vm.read_int(320, 1).unwrap(), 0x65e5);
        assert_eq!(vm.read_int(322, 1).unwrap(), 0x672c);
        assert_eq!(vm.read_int(324, 1).unwrap(), 0);
        vm.set_native_abi_profile(NativeAbiProfile::Anipani);
        assert_eq!(
            call(
                &mut vm,
                0x20,
                vec![Value::Int(0), Value::Ptr(256), Value::Int(1)]
            ),
            Value::Int(1)
        );
        assert_eq!(
            call(&mut vm, 0x21, vec![Value::Ptr(340), Value::Ptr(256)]),
            Value::None
        );
        assert_eq!(vm.read_shadowed_c_string(340).unwrap(), "日本");
        assert_eq!(call(&mut vm, 0x00, vec![Value::Int(1)]), Value::Int(1));
    }
    #[test]
    fn sentence_lookup_decodes_bcs_keys_and_publishes_utf8() {
        let mut vm = Vm::new();
        vm.set_native_abi_profile(NativeAbiProfile::ModernFused);
        vm.set_game_encodings(SHIFT_JIS, GBK);
        let (input, key, output) = (0x2000, 0x3000, 0x4000);

        let mut table = 1u32.to_le_bytes().to_vec();
        table.extend(b"chapter\0");
        table.extend(1u32.to_le_bytes());
        table.extend("母\0简体\0".as_bytes());
        let range = vm.resolve_write_range(input, table.len()).unwrap();
        vm.memory[range].copy_from_slice(&table);
        assert_eq!(
            call(&mut vm, 0xd8, vec![Value::Ptr(input), Value::Int(table.len() as i32)]),
            Value::Int(1),
        );
        vm.write_raw_c_string_bytes(key, &[0xc4, 0xb8]).unwrap();
        vm.remember_guest_string(key, 3, GBK);
        assert_eq!(
            call(&mut vm, 0xda, vec![
                Value::Ptr(output), Value::Str("chapter".into()), Value::Ptr(key),
            ]),
            Value::Int("简体".len() as i32),
        );
        assert_eq!(vm.read_c_string(output).unwrap(), "简体");
        assert_eq!(vm.guest_string_encoding(output), Some(UTF_8));
    }

    #[test]
    fn version_system_history_entropy_and_incremental_sentence_groups() {
        let mut vm = Vm::new();
        vm.set_native_abi_profile(NativeAbiProfile::ModernFused);
        vm.stack = vec![Value::Ptr(256), Value::Int(4)];
        assert_eq!(
            vm.try_version_system(&mut Host, 0x80, 3).unwrap(),
            Some(Value::Int(1))
        );
        assert_eq!(
            (0..4)
                .map(|i| vm.read_int(256 + i * 4, 2).unwrap())
                .collect::<Vec<_>>(),
            [17, 16, 15, 0]
        );
        assert_eq!(call(&mut vm, 6, vec![Value::Int(-10)]), Value::Int(-9));
        assert_eq!(call(&mut vm, 6, vec![Value::Int(i32::MIN)]), Value::Int(-1));
        for (group, text) in [("one", "first"), ("two", "second"), ("one", "replacement")] {
            let mut bytes = 1u32.to_le_bytes().to_vec();
            bytes.extend(group.as_bytes());
            bytes.push(0);
            bytes.extend(1u32.to_le_bytes());
            bytes.extend(b"key\0");
            bytes.extend(text.as_bytes());
            bytes.push(0);
            let range = vm.resolve_write_range(512, bytes.len()).unwrap();
            vm.memory[range].copy_from_slice(&bytes);
            assert_eq!(
                call(
                    &mut vm,
                    0xd8,
                    vec![Value::Ptr(512), Value::Int(bytes.len() as i32)]
                ),
                Value::Int(1)
            );
        }
        assert_eq!(
            call(
                &mut vm,
                0xda,
                vec![
                    Value::Ptr(1024),
                    Value::Str("one".into()),
                    Value::Str("key".into())
                ]
            ),
            Value::Int(11)
        );
        assert_eq!(vm.read_shadowed_c_string(1024).unwrap(), "replacement");
        assert_eq!(
            call(
                &mut vm,
                0xda,
                vec![
                    Value::Int(0),
                    Value::Str("two".into()),
                    Value::Str("key".into())
                ]
            ),
            Value::Int(6)
        );
        assert_eq!(
            call(&mut vm, 0xd8, vec![Value::Int(0), Value::Int(42)]),
            Value::Int(1)
        );
        assert_eq!(
            call(
                &mut vm,
                0xda,
                vec![
                    Value::Int(0),
                    Value::Str("two".into()),
                    Value::Str("key".into())
                ]
            ),
            Value::Int(0)
        );
    }

    #[test]
    fn truncated_or_mixed_utf8_bytes_do_not_fault_string_scans() {
        // Three valid UTF-8 chars make encoding_kind(..., 3) return 1 (UTF-8),
        // followed by a truncated 3-byte sequence (0xe4, 0xb8) or raw CP932 byte.
        let mut mixed = "一二三".as_bytes().to_vec();
        mixed.extend_from_slice(&[0xe4, 0xb8]);
        assert_eq!(encoding_kind(&mixed, 3), 1);
        assert_eq!(character_info(&[0xe4, 0xb8], CharacterEncoding::Utf8).unwrap(), (1, 0xe4, true));
        assert_eq!(character_info(&[0xff], CharacterEncoding::Utf8).unwrap(), (1, 0xff, true));
        assert_eq!(find_native_string(&mixed, "二".as_bytes(), CharacterEncoding::Utf8).unwrap(), Some(3));
        assert_eq!(find_native_string(&mixed, b"missing", CharacterEncoding::Utf8).unwrap(), None);
        let (replaced, count) = replace_native_string(&mixed, "二".as_bytes(), "四".as_bytes(), CharacterEncoding::Utf8).unwrap();
        assert_eq!(count, 1);
        assert!(replaced.starts_with("一四三".as_bytes()));
    }

    #[test]
    fn abi_extensions_enable_four_output_6c_and_wide_69_on_anipani() {
        let mut vm = Vm::new();
        vm.set_native_abi_profile(NativeAbiProfile::Anipani);
        let ext = NativeAbiExtensions {
            bp6c_pushes_width: true,
            bp69_wide_compare: true,
            sys81_01: true,
            graph91_04: true,
            graph92_94: true,
            graph92_95: true,
            user_b0_c8: true,
            ..NativeAbiExtensions::default()
        };
        vm.set_native_abi_extensions(ext);
        assert_eq!(vm.effective_arg_count(0x81, 0x01), Some(0));
        assert_eq!(vm.effective_output_count(0x81, 0x01), 1);
        assert_eq!(vm.effective_arg_count(0x91, 0x04), Some(6));
        assert!(vm.effective_procedure(0x91, 0x04));
        assert_eq!(vm.effective_arg_count(0xb0, 0xc8), Some(2));
        assert_eq!(vm.effective_output_count(0xb0, 0xc8), 0);

        // BP 0x6C on a 3-byte UTF-8 character pushes width=3 before code, double, delimiter.
        let utf8_char = "中\0".as_bytes();
        for (i, &b) in utf8_char.iter().enumerate() {
            vm.write_int(256 + i as u32, 0, u32::from(b)).unwrap();
        }
        let prog6c = ethornell_script::parse_bp_program(Some("6c".into()), &[0x6c, 0x17]);
        vm.start(&prog6c);
        vm.stack = vec![Value::Ptr(256)];
        vm.run_loaded(&mut Host, &VmRunOptions::default());
        assert_eq!(vm.stack, vec![Value::Int(3), Value::Int('中' as i32), Value::Int(1), Value::Int(0)]);

        // BP 0x69 compares CP932 bytes against UTF-8 bytes as equal Unicode strings.
        let sjis = encoding_rs::SHIFT_JIS.encode("日本").0.into_owned();
        let utf8 = "日本".as_bytes();
        for (i, &b) in sjis.iter().chain([0].iter()).enumerate() {
            vm.write_int(300 + i as u32, 0, u32::from(b)).unwrap();
        }
        for (i, &b) in utf8.iter().chain([0].iter()).enumerate() {
            vm.write_int(320 + i as u32, 0, u32::from(b)).unwrap();
        }
        let prog69 = ethornell_script::parse_bp_program(Some("69".into()), &[0x69, 0x17]);
        vm.start(&prog69);
        vm.stack = vec![Value::Ptr(300), Value::Ptr(320)];
        vm.run_loaded(&mut Host, &VmRunOptions::default());
        assert_eq!(vm.stack, vec![Value::Int(1)]);
    }

    #[test]
    fn sys80_ec_extension_dispatches_on_tayutama_and_falls_back_cleanly() {
        struct DllPresentHost;
        impl SysApi for DllPresentHost {
            fn call_sys(&mut self, _: &mut NativeCallFrame) -> VmResult<Value> {
                Ok(Value::None)
            }
            fn path_exists(&mut self, path: &str) -> bool {
                path.eq_ignore_ascii_case("OnlineStorageManager.dll")
            }
        }
        impl crate::GraphApi for DllPresentHost {
            fn call_graph(&mut self, _: &mut NativeCallFrame) -> VmResult<Value> {
                Ok(Value::None)
            }
        }
        impl crate::SoundApi for DllPresentHost {
            fn call_sound(&mut self, _: &mut NativeCallFrame) -> VmResult<Value> {
                Ok(Value::None)
            }
        }

        let mut vm = Vm::new();
        vm.set_native_abi_profile(NativeAbiProfile::Tayutama);
        vm.set_native_abi_extensions(NativeAbiExtensions {
            sys80_ec: true,
            ..NativeAbiExtensions::default()
        });
        assert_eq!(vm.effective_arg_count(0x80, 0xec), Some(2));
        assert_eq!(vm.effective_output_count(0x80, 0xec), 1);
        assert!(vm.effective_strict_support(NativeOpcode {
            group: 0x80,
            id: 0xec,
        }));

        let name = b"OnlineStorageManager.dll\0";
        for (i, &b) in name.iter().enumerate() {
            vm.write_int(400 + i as u32, 0, u32::from(b)).unwrap();
        }
        vm.stack = vec![Value::Ptr(350), Value::Ptr(400)];
        let result = vm
            .try_version_system(&mut DllPresentHost, 0x80, 0xec)
            .expect("missing portable DLL implementation must not abort VM");
        assert_eq!(result, Some(Value::Int(1)));
    }

    #[test]
    fn legacy_sys80_ec_through_ef_preserve_fingerprint_xor_and_comap_contract() {
        #[derive(Default)]
        struct ComapHost {
            comap: Option<Vec<u8>>,
        }
        impl SysApi for ComapHost {
            fn call_sys(&mut self, _: &mut NativeCallFrame) -> VmResult<Value> {
                unreachable!()
            }
            fn read_user_file_bytes(&mut self, path: &str) -> Option<Vec<u8>> {
                path.eq_ignore_ascii_case("comap.dat")
                    .then(|| self.comap.clone())
                    .flatten()
            }
        }
        impl crate::GraphApi for ComapHost {
            fn call_graph(&mut self, _: &mut NativeCallFrame) -> VmResult<Value> {
                unreachable!()
            }
        }
        impl crate::SoundApi for ComapHost {
            fn call_sound(&mut self, _: &mut NativeCallFrame) -> VmResult<Value> {
                unreachable!()
            }
        }

        let mut vm = Vm::new();
        vm.set_native_abi_profile(NativeAbiProfile::Tayutama);
        vm.set_native_abi_extensions(NativeAbiExtensions {
            sys80_ec_legacy: true,
            ..NativeAbiExtensions::default()
        });
        for (id, argc) in [(0xec, 0), (0xed, 1), (0xee, 0), (0xef, 1)] {
            assert!(vm.effective_strict_support(NativeOpcode { group: 0x80, id }));
            assert_eq!(vm.effective_arg_count(0x80, id), Some(argc));
            assert_eq!(vm.effective_output_count(0x80, id), 1);
        }

        let mut host = ComapHost::default();
        // Absent comap.dat: 80:EC returns 0, 80:ED returns 0.
        let prog_ec = ethornell_script::parse_bp_program(None, &[0x80, 0xec, 0x17]);
        vm.start(&prog_ec);
        vm.stack = vec![Value::Int(77)];
        let report = vm.run_loaded(&mut host, &VmRunOptions { fail_on_stub: true, ..Default::default() });
        assert_eq!(report.stop_reason, VmStopReason::Completed);
        assert_eq!(vm.stack, vec![Value::Int(77), Value::Int(0)]);

        let prog_ed = ethornell_script::parse_bp_program(None, &[0x80, 0xed, 0x17]);
        vm.start(&prog_ed);
        vm.stack = vec![Value::Int(77), Value::Ptr(0x1000)];
        let report = vm.run_loaded(&mut host, &VmRunOptions { fail_on_stub: true, ..Default::default() });
        assert_eq!(report.stop_reason, VmStopReason::Completed);
        assert_eq!(vm.stack, vec![Value::Int(77), Value::Int(0)]);

        // 80:EE (0->1) and 80:EF (1->1) satisfy `ee() ^ ef(key) == key`.
        let prog_ee = ethornell_script::parse_bp_program(None, &[0x80, 0xee, 0x17]);
        vm.start(&prog_ee);
        vm.stack = vec![Value::Int(99)];
        let report = vm.run_loaded(&mut host, &VmRunOptions { fail_on_stub: true, ..Default::default() });
        assert_eq!(report.stop_reason, VmStopReason::Completed);
        assert_eq!(vm.stack.len(), 2);
        let machine_id = vm.stack[1].as_i32() as u32;
        assert_eq!(vm.stack[0], Value::Int(99));

        let key = 0x1357_9bdfu32;
        let prog_ef = ethornell_script::parse_bp_program(None, &[0x80, 0xef, 0x17]);
        vm.start(&prog_ef);
        vm.stack = vec![Value::Int(99), Value::Int(key as i32)];
        let report = vm.run_loaded(&mut host, &VmRunOptions { fail_on_stub: true, ..Default::default() });
        assert_eq!(report.stop_reason, VmStopReason::Completed);
        assert_eq!(vm.stack.len(), 2);
        let xored = vm.stack[1].as_i32() as u32;
        assert_eq!(machine_id ^ xored, key);

        // Present valid comap.dat: 80:EC returns 1 and 80:ED writes all 0x404 bytes.
        let mut comap = vec![0u8; 0x404];
        comap[0..4].copy_from_slice(&0x21a0_bb7fu32.to_le_bytes());
        let mask = 0xa5a5_5a5au32;
        let idx = 3u32;
        comap[0x100..0x104].copy_from_slice(&mask.to_le_bytes());
        comap[0x128..0x12c].copy_from_slice(&idx.to_le_bytes());
        comap[4 + (idx as usize) * 4..8 + (idx as usize) * 4]
            .copy_from_slice(&(machine_id ^ mask).to_le_bytes());
        comap[0x400..0x404].copy_from_slice(&0xfeed_faceu32.to_le_bytes());
        host.comap = Some(comap.clone());

        vm.start(&prog_ec);
        vm.stack = vec![];
        let report = vm.run_loaded(&mut host, &VmRunOptions { fail_on_stub: true, ..Default::default() });
        assert_eq!(report.stop_reason, VmStopReason::Completed);
        assert_eq!(vm.stack, vec![Value::Int(1)]);

        vm.start(&prog_ed);
        vm.stack = vec![Value::Ptr(0x1000)];
        let report = vm.run_loaded(&mut host, &VmRunOptions { fail_on_stub: true, ..Default::default() });
        assert_eq!(report.stop_reason, VmStopReason::Completed);
        assert_eq!(vm.stack, vec![Value::Int(1)]);
        assert_eq!(&vm.memory[0x1000..0x1404], comap.as_slice());
    }

    #[test]
    fn sys80_dc_and_3a_void_extensions_suppress_stack_push() {
        let mut vm = Vm::new();
        vm.set_native_abi_profile(NativeAbiProfile::Tayutama);
        vm.write_raw_c_string_bytes(0x400, b"label").unwrap();
        let prog_dc = ethornell_script::parse_bp_program(None, &[0x80, 0xdc, 0x17]);

        // Default (1.614.1+): pushes interned index 0.
        vm.start(&prog_dc);
        vm.stack = vec![Value::Int(55), Value::Int(0), Value::Ptr(0x400)];
        let report = vm.run_loaded(&mut Host, &VmRunOptions { fail_on_stub: true, ..Default::default() });
        assert_eq!(report.stop_reason, VmStopReason::Completed);
        assert_eq!(vm.stack, vec![Value::Int(55), Value::Int(0)]);

        // Legacy void (<=1.588.3): pops 2 and pushes 0.
        vm.set_native_abi_extensions(NativeAbiExtensions {
            sys80_dc_void: true,
            sys80_3a_void: true,
            ..NativeAbiExtensions::default()
        });
        vm.start(&prog_dc);
        vm.stack = vec![Value::Int(55), Value::Int(0), Value::Ptr(0x400)];
        let report = vm.run_loaded(&mut Host, &VmRunOptions { fail_on_stub: true, ..Default::default() });
        assert_eq!(report.stop_reason, VmStopReason::Completed);
        assert_eq!(vm.stack, vec![Value::Int(55)]);

        let prog_3a = ethornell_script::parse_bp_program(None, &[0x80, 0x3a, 0x17]);
        vm.start(&prog_3a);
        vm.stack = vec![Value::Int(66), Value::Ptr(0x500), Value::Int(0)];
        let report = vm.run_loaded(&mut Host, &VmRunOptions { fail_on_stub: true, ..Default::default() });
        assert_eq!(report.stop_reason, VmStopReason::Completed);
        assert_eq!(vm.stack, vec![Value::Int(66)]);
    }

    #[test]
    fn sys81_80_and_1636_extensions_dispatch_on_tayutama_without_anipani_promotion() {
        let mut vm = Vm::new();
        vm.set_native_abi_profile(NativeAbiProfile::Tayutama);
        vm.set_native_abi_extensions(NativeAbiExtensions {
            sys80_03: true,
            sys81_80: true,
            sys81_8c: true,
            sys81_b8: true,
            ..NativeAbiExtensions::default()
        });
        assert!(vm.effective_strict_support(NativeOpcode { group: 0x81, id: 0x80 }));
        assert!(vm.effective_strict_support(NativeOpcode { group: 0x80, id: 0x03 }));
        assert!(vm.effective_strict_support(NativeOpcode { group: 0x81, id: 0xb8 }));
        assert!(vm.effective_strict_support(NativeOpcode { group: 0x81, id: 0x8c }));

        // 0x80:0x03 writes 2 history words and pushes 1.
        let prog_03 = ethornell_script::parse_bp_program(None, &[0x80, 0x03, 0x17]);
        vm.start(&prog_03);
        vm.stack = vec![Value::Ptr(0x300), Value::Int(2)];
        let report = vm.run_loaded(&mut Host, &VmRunOptions { fail_on_stub: true, ..Default::default() });
        assert_eq!(report.stop_reason, VmStopReason::Completed);
        assert_eq!(vm.stack, vec![Value::Int(1)]);
        assert_eq!(vm.read_int(0x300, 2).unwrap(), 17);
        assert_eq!(vm.read_int(0x304, 2).unwrap(), 16);

        // 0x81:0x80 (restore_gdb_buffers) pops 5 args and pushes 0 when file absent.
        vm.write_raw_c_string_bytes(0x600, b"missing.gdb").unwrap();
        let prog_80 = ethornell_script::parse_bp_program(None, &[0x81, 0x80, 0x17]);
        vm.start(&prog_80);
        vm.stack = vec![
            Value::Int(42),
            Value::Ptr(0x700),
            Value::Ptr(0x704),
            Value::Ptr(0x708),
            Value::Ptr(0x70c),
            Value::Ptr(0x600),
        ];
        let report = vm.run_loaded(&mut Host, &VmRunOptions { fail_on_stub: true, ..Default::default() });
        assert_eq!(report.stop_reason, VmStopReason::Completed);
        assert_eq!(vm.stack, vec![Value::Int(42), Value::Int(0)]);

        // 0x81:0x8C pops 2 args and pushes 1.
        let prog_8c = ethornell_script::parse_bp_program(None, &[0x81, 0x8c, 0x17]);
        vm.start(&prog_8c);
        vm.stack = vec![Value::Int(11), Value::Ptr(0x700), Value::Int(0)];
        let report = vm.run_loaded(&mut Host, &VmRunOptions { fail_on_stub: true, ..Default::default() });
        assert_eq!(report.stop_reason, VmStopReason::Completed);
        assert_eq!(vm.stack, vec![Value::Int(11), Value::Int(1)]);
    }

    #[test]
    fn utf8_scenario_preserves_utf8_in_81_21_and_b0_80_while_keeping_sjis_labels_intact() {
        struct Host;
        impl SysApi for Host {
            fn call_sys(&mut self, _: &mut NativeCallFrame) -> VmResult<Value> {
                Ok(Value::None)
            }
        }
        impl GraphApi for Host {
            fn call_graph(&mut self, _: &mut NativeCallFrame) -> VmResult<Value> {
                Ok(Value::None)
            }
        }
        impl SoundApi for Host {
            fn call_sound(&mut self, _: &mut NativeCallFrame) -> VmResult<Value> {
                Ok(Value::None)
            }
        }

        let mut vm = Vm::new();
        vm.set_native_abi_profile(NativeAbiProfile::Anipani);
        vm.set_game_encodings(SHIFT_JIS, UTF_8);
        vm.set_graph_text_encoding(UTF_8);

        // 1. 0x81:0x21 preserves already-UTF-8 strings under a UTF-8 scenario
        // without double-decoding them as CP932, while still converting Shift-JIS.
        let modal = "未满18岁的人无法进行游戏。请谅解。";
        vm.write_raw_c_string_bytes(0x300, modal.as_bytes()).unwrap();
        vm.stack = vec![Value::Ptr(0x400), Value::Ptr(0x300)];
        assert_eq!(
            vm.try_builtin_sys_with_api(&mut Host, 0x81, 0x21).unwrap(),
            Some(Value::None)
        );
        assert_eq!(vm.read_c_string_bytes(0x400).unwrap(), modal.as_bytes());
        assert_eq!(vm.read_c_string(0x400).unwrap(), modal);

        let sjis_font = SHIFT_JIS.encode("ＭＳ ゴシック").0.into_owned();
        vm.write_raw_c_string_bytes(0x500, &sjis_font).unwrap();
        vm.stack = vec![Value::Ptr(0x600), Value::Ptr(0x500)];
        assert_eq!(
            vm.try_builtin_sys_with_api(&mut Host, 0x81, 0x21).unwrap(),
            Some(Value::None)
        );
        assert_eq!(vm.read_c_string_bytes(0x600).unwrap(), "ＭＳ ゴシック".as_bytes());

        // 2. UserB0_80_ShowMessage normalizes untagged UTF-8 modals as UTF-8
        // and falls back to Shift-JIS for untranslated Shift-JIS modals.
        vm.write_raw_c_string_bytes(0x700, modal.as_bytes()).unwrap();
        vm.stack = vec![Value::Ptr(0x700)];
        vm.normalize_user_string_args(0xb0, 0x80).unwrap();
        assert_eq!(vm.stack, vec![Value::Str(modal.to_owned())]);

        let sjis_err = SHIFT_JIS.encode("指定されたラベルは見つかりませんでした。").0.into_owned();
        vm.write_raw_c_string_bytes(0x800, &sjis_err).unwrap();
        vm.stack = vec![Value::Ptr(0x800)];
        vm.normalize_user_string_args(0xb0, 0x80).unwrap();
        assert_eq!(
            vm.stack,
            vec![Value::Str("指定されたラベルは見つかりませんでした。".to_owned())]
        );

        // 3. Invalid-UTF-8 Shift-JIS bytes tagged under a UTF-8 scenario fall
        // back to Shift-JIS during GuestStringBytes::decode / wide 0x69 streq.
        let sjis_label = SHIFT_JIS.encode("__泡_はるよめ").0.into_owned();
        let tagged_sjis = GuestStringBytes {
            bytes: sjis_label.clone(),
            encoding: Some(UTF_8),
        };
        let untagged_sjis = GuestStringBytes {
            bytes: sjis_label,
            encoding: None,
        };
        assert_eq!(
            tagged_sjis.decode(6, SHIFT_JIS),
            untagged_sjis.decode(6, SHIFT_JIS)
        );
        assert_eq!(tagged_sjis.decode(6, SHIFT_JIS), "__泡_はるよめ");
    }
}

fn native_checksum_key(path:&str)->String {path.replace('\\',"/").to_lowercase()}
impl Vm {
    /// Installs the owned counterpart of CArchive entry+104. Native archives
    /// may have no integrity record (81:34 returns 10), which is distinct from
    /// a matching checksum. No on-disk value is treated as a process pointer.
    pub fn register_native_resource_checksum(&mut self,archive:&str,file:&str,checksum:Option<[u32;2]>) {
        let key=(native_checksum_key(archive),native_checksum_key(file));
        let mut state=self.system81_shared.lock().expect("system81 state poisoned");
        if let Some(checksum)=checksum {state.resource_checksums.insert(key,checksum);} else {state.resource_checksums.remove(&key);}
    }
}
