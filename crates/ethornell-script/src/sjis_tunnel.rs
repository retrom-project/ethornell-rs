//! Shift-JIS tunnel encoding (`sjis_ext.bin`) used by fan-translation patches.
//!
//! Tunnel encoding preserves standard Shift-JIS (CP932) byte sequences while
//! remapping unused low trail bytes (`0x01..=0x3F`, excluding whitespace and
//! CSV/script delimiters `0x09`, `0x0A`, `0x0D`, `0x20`, `0x2C`) after valid
//! Shift-JIS lead bytes (`0x81..=0x9F`, `0xE0..=0xFC`) into a flat UTF-16LE
//! BMP lookup table (`sjis_ext.bin`).

use encoding_rs::SHIFT_JIS;
use std::collections::HashMap;

const MAX_LEAD_COUNT: usize = 60; // 0x81..=0x9F (31) + 0xE0..=0xFC (29)
const TRAILS_PER_LEAD: usize = 58; // 0x01..=0x3F (63) minus 5 excluded bytes
const MAX_TUNNEL_ENTRIES: usize = MAX_LEAD_COUNT * TRAILS_PER_LEAD;
const MAX_TABLE_BYTES: usize = 65_536;

/// Excluded low trail bytes that retain their ASCII control/delimiter meaning.
const EXCLUDED_TRAILS: [u8; 5] = [0x09, 0x0A, 0x0D, 0x20, 0x2C];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SjisTunnelTable {
    entries: Vec<char>,
    reverse: HashMap<char, [u8; 2]>,
}

impl SjisTunnelTable {
    /// Parse a `sjis_ext.bin` UTF-16LE BMP character table.
    pub fn from_utf16le_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 2 || bytes.len() % 2 != 0 || bytes.len() > MAX_TABLE_BYTES {
            return None;
        }
        let entry_count = (bytes.len() / 2).min(MAX_TUNNEL_ENTRIES);
        let mut entries = Vec::with_capacity(entry_count);
        let mut reverse = HashMap::with_capacity(entry_count);
        let mut has_non_nul = false;

        for (index, chunk) in bytes.chunks_exact(2).take(entry_count).enumerate() {
            let code_unit = u16::from_le_bytes([chunk[0], chunk[1]]);
            let ch = char::from_u32(u32::from(code_unit)).unwrap_or('\u{FFFD}');
            if ch != '\0' && ch != '\u{FFFD}' {
                has_non_nul = true;
                if let Some(pair) = Self::index_to_pair(index) {
                    reverse.entry(ch).or_insert(pair);
                }
            }
            entries.push(ch);
        }

        if !has_non_nul {
            return None;
        }

        Some(Self { entries, reverse })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Map a `(lead, trail)` Shift-JIS tunnel byte pair to its 0-based table index.
    pub fn tunnel_index(lead: u8, trail: u8) -> Option<usize> {
        let hi = match lead {
            0x81..=0x9F => (lead - 0x81) as usize,
            0xE0..=0xFC => (lead - 0xC1) as usize,
            _ => return None,
        };
        if trail == 0 || trail >= 0x40 || EXCLUDED_TRAILS.contains(&trail) {
            return None;
        }
        let mut adjusted = trail;
        for &skip in EXCLUDED_TRAILS.iter().rev() {
            if adjusted > skip {
                adjusted -= 1;
            }
        }
        Some(hi * TRAILS_PER_LEAD + usize::from(adjusted - 1))
    }

    /// Map a 0-based table index back to its `(lead, trail)` byte pair.
    pub fn index_to_pair(index: usize) -> Option<[u8; 2]> {
        if index >= MAX_TUNNEL_ENTRIES {
            return None;
        }
        let hi = index / TRAILS_PER_LEAD;
        let lo = (index % TRAILS_PER_LEAD) as u8;
        let lead = if hi <= 30 {
            0x81 + hi as u8
        } else {
            0xC1 + hi as u8
        };
        let mut trail = lo + 1;
        for skip in EXCLUDED_TRAILS {
            if trail >= skip {
                trail += 1;
            }
        }
        Some([lead, trail])
    }

    /// Look up a single `(lead, trail)` pair in the tunnel table.
    pub fn lookup(&self, lead: u8, trail: u8) -> Option<char> {
        let index = Self::tunnel_index(lead, trail)?;
        self.entries
            .get(index)
            .copied()
            .filter(|&ch| ch != '\0' && ch != '\u{FFFD}')
    }

    /// Decode a Shift-JIS byte slice with tunnel extensions applied.
    pub fn decode(&self, bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len());
        let mut span_start = 0usize;
        let mut i = 0usize;

        while i < bytes.len() {
            let b0 = bytes[i];
            if matches!(b0, 0x81..=0x9F | 0xE0..=0xFC) && i + 1 < bytes.len() {
                let b1 = bytes[i + 1];
                if let Some(ch) = self.lookup(b0, b1) {
                    if span_start < i {
                        out.push_str(
                            &SHIFT_JIS
                                .decode_without_bom_handling(&bytes[span_start..i])
                                .0,
                        );
                    }
                    out.push(ch);
                    i += 2;
                    span_start = i;
                    continue;
                }
                if matches!(b1, 0x40..=0x7E | 0x80..=0xFC) {
                    i += 2;
                    continue;
                }
            }
            i += 1;
        }

        if span_start < bytes.len() {
            out.push_str(
                &SHIFT_JIS
                    .decode_without_bom_handling(&bytes[span_start..])
                    .0,
            );
        }
        out
    }

    /// Encode text into Shift-JIS + tunnel bytes, returning `(bytes, had_unmappable)`.
    pub fn try_encode(&self, text: &str) -> (Vec<u8>, bool) {
        let (encoded, _, errors) = SHIFT_JIS.encode(text);
        if !errors {
            return (encoded.into_owned(), false);
        }
        let mut out = Vec::with_capacity(text.len());
        let mut had_errors = false;
        for ch in text.chars() {
            let mut utf8 = [0u8; 4];
            let (bytes, _, error) = SHIFT_JIS.encode(ch.encode_utf8(&mut utf8));
            if !error {
                out.extend_from_slice(&bytes);
            } else if let Some(&pair) = self.reverse.get(&ch) {
                out.extend_from_slice(&pair);
            } else {
                out.push(b'?');
                had_errors = true;
            }
        }
        (out, had_errors)
    }

    /// Encode text into Shift-JIS + tunnel bytes, replacing unmappable characters with `?`.
    pub fn encode(&self, text: &str) -> Vec<u8> {
        self.try_encode(text).0
    }

    /// Return true when `bytes` contains at least one valid tunnel pair mapped by this table.
    pub fn contains_tunnel_pairs(&self, bytes: &[u8]) -> bool {
        let mut i = 0usize;
        while i < bytes.len() {
            let b0 = bytes[i];
            if matches!(b0, 0x81..=0x9F | 0xE0..=0xFC) && i + 1 < bytes.len() {
                let b1 = bytes[i + 1];
                if self.lookup(b0, b1).is_some() {
                    return true;
                }
                if matches!(b1, 0x40..=0x7E | 0x80..=0xFC) {
                    i += 2;
                    continue;
                }
            }
            i += 1;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_from_chars(chars: &[char]) -> SjisTunnelTable {
        let mut bytes = Vec::with_capacity(chars.len() * 2);
        for &ch in chars {
            bytes.extend_from_slice(&(ch as u16).to_le_bytes());
        }
        SjisTunnelTable::from_utf16le_bytes(&bytes).expect("valid tunnel table")
    }

    #[test]
    fn tunnel_index_and_pair_roundtrip_all_3480_slots() {
        for index in 0..MAX_TUNNEL_ENTRIES {
            let [lead, trail] = SjisTunnelTable::index_to_pair(index).expect("valid pair");
            assert!(matches!(lead, 0x81..=0x9F | 0xE0..=0xFC));
            assert!((0x01..=0x3F).contains(&trail));
            assert!(!EXCLUDED_TRAILS.contains(&trail));
            assert_eq!(SjisTunnelTable::tunnel_index(lead, trail), Some(index));
        }
        for &excluded in &EXCLUDED_TRAILS {
            assert_eq!(SjisTunnelTable::tunnel_index(0x81, excluded), None);
        }
        assert_eq!(SjisTunnelTable::tunnel_index(0x81, 0x00), None);
        assert_eq!(SjisTunnelTable::tunnel_index(0x81, 0x40), None);
    }

    #[test]
    fn decodes_and_encodes_mixed_shift_jis_and_tunnel_chinese_text() {
        // Indices 0..8 map to (0x81, 0x01..=0x08); index 8 maps to (0x81, 0x0B) skipping 0x09/0x0A.
        let table = table_from_chars(&['这', '里', '门', '临', '时', '课', '还', '当', '书']);
        // Standard Shift-JIS for "朝着校" + tunnel "门" (81 03) + Shift-JIS "走去，" + tunnel "书" (81 0B)
        let mut raw = Vec::new();
        raw.extend_from_slice(&SHIFT_JIS.encode("朝着校").0);
        raw.extend_from_slice(&[0x81, 0x03]); // 门
        raw.extend_from_slice(&SHIFT_JIS.encode("走去，").0);
        raw.extend_from_slice(&[0x81, 0x0B]); // 书 (index 8)

        assert!(table.contains_tunnel_pairs(&raw));
        let decoded = table.decode(&raw);
        assert_eq!(decoded, "朝着校门走去，书");
        assert!(!decoded.contains('\u{FFFD}'));

        let (reencoded, had_errors) = table.try_encode(&decoded);
        assert!(!had_errors);
        assert_eq!(reencoded, raw);
    }

    #[test]
    fn does_not_misinterpret_standard_sjis_trail_byte_as_tunnel_lead() {
        let table = table_from_chars(&['门']);
        // "あ" in Shift-JIS is 0x82 0xA0; "亜" is 0x88 0x9F. Follow "亜" with 0x01 (ASCII SOH).
        // The 0x9F trail byte of "亜" must NOT pair with the following 0x01 as a tunnel char!
        let bytes = [0x88, 0x9F, 0x01];
        assert!(!table.contains_tunnel_pairs(&bytes));
        assert_eq!(table.decode(&bytes), "亜\u{0001}");
    }
}
