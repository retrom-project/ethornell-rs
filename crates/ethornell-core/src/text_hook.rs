use std::collections::HashMap;

use crate::{EthornellError, Result};

pub const TEXT_HOOK_MAGIC: &[u8; 8] = b"RTXTTHK1";
pub const TEXT_HOOK_VERSION: u32 = 1;
pub const TEXT_HOOK_FLAG_FONT_PRIORITY: u32 = 1 << 0;

const MAX_TEXT_HOOK_BYTES: usize = 64 * 1024 * 1024;
const MAX_SECTION_ENTRIES: usize = 2_000_000;
const MAX_STRING_BYTES: usize = 1_048_576;

/// Unified zero-latency `RTXTTHK1` text hook dictionary loaded into the core.
///
/// Supports O(1) exact UTF-8 lookups (`by_text` / `speakers`), `【speaker】`
/// wrapper resolution, whitespace-preserving trimmed fallback, BGI `\x0c`
/// page-feed splitting, and BGI `<...>` markup preservation without any
/// synchronous host callback.
#[derive(Clone, Debug, Default)]
pub struct TextHook {
    active: bool,
    font_priority: bool,
    speakers: HashMap<String, String>,
    by_id: HashMap<String, String>,
    by_text: HashMap<String, String>,
}

impl TextHook {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 28 || bytes.len() > MAX_TEXT_HOOK_BYTES {
            return Err(EthornellError::Parse(format!(
                "RTXTTHK1 payload size {} is out of bounds",
                bytes.len()
            )));
        }
        if &bytes[..8] != TEXT_HOOK_MAGIC {
            return Err(EthornellError::Parse("RTXTTHK1 has invalid magic".into()));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().expect("4-byte version"));
        if version != TEXT_HOOK_VERSION {
            return Err(EthornellError::Parse(format!(
                "RTXTTHK1 unsupported version {version}"
            )));
        }
        let flags = u32::from_le_bytes(bytes[12..16].try_into().expect("4-byte flags"));
        let font_priority = (flags & TEXT_HOOK_FLAG_FONT_PRIORITY) != 0;

        let mut pos = 16usize;
        let speakers = read_section(bytes, &mut pos, "speakers")?;
        let by_id = read_section(bytes, &mut pos, "by_id")?;
        let by_text = read_section(bytes, &mut pos, "by_text")?;
        if pos != bytes.len() {
            return Err(EthornellError::Parse(format!(
                "RTXTTHK1 has {} trailing bytes",
                bytes.len() - pos
            )));
        }

        let active = !speakers.is_empty() || !by_id.is_empty() || !by_text.is_empty();
        Ok(Self {
            active,
            font_priority,
            speakers,
            by_id,
            by_text,
        })
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn font_priority(&self) -> bool {
        self.font_priority
    }

    pub fn resolve_by_id(&self, id: &str) -> Option<&str> {
        if !self.active {
            return None;
        }
        self.by_id.get(id).map(String::as_str)
    }

    /// Resolve display text:
    /// 1. Full text (`by_text`, `speakers`, `\r\n` normalization, `【speaker】`,
    ///    whitespace-preserving trimmed match, outer BGI style tag preservation,
    ///    and inline `<r>` ruby tag fallback).
    /// 2. If text contains `\x0c` page-feed, resolve per page while preserving `\x0c`.
    /// 3. If text contains multiple non-empty `\n`-separated lines, resolve per line.
    pub fn resolve_text(&self, text: &str) -> Option<String> {
        if !self.active || text.is_empty() {
            return None;
        }
        if let Some(mapped) = self.resolve_text_whole(text) {
            return Some(mapped);
        }
        if text.contains('\x0c') {
            let mut changed = false;
            let mut pages = Vec::new();
            for page in text.split('\x0c') {
                if let Some(mapped) = self.resolve_text_no_pagefeed(page) {
                    changed = true;
                    pages.push(mapped);
                } else {
                    pages.push(page.to_owned());
                }
            }
            if changed {
                return Some(pages.join("\x0c"));
            }
            return None;
        }
        self.resolve_multiline(text)
    }

    /// Resolve speaker name: checks `speakers`, then `by_text`, then `【speaker】`,
    /// then whitespace-preserving trimmed match.
    pub fn resolve_speaker(&self, name: &str) -> Option<String> {
        if !self.active || name.is_empty() {
            return None;
        }
        if let Some(mapped) = self.speakers.get(name) {
            return Some(mapped.clone());
        }
        if let Some(mapped) = self.by_text.get(name) {
            return Some(mapped.clone());
        }
        let (leading, trimmed, trailing) = split_whitespace(name);
        if trimmed.is_empty() {
            return None;
        }
        if let Some(inner) = trimmed
            .strip_prefix('\u{3010}')
            .and_then(|rest| rest.strip_suffix('\u{3011}'))
        {
            if let Some(mapped) = self.speakers.get(inner) {
                return Some(format!("{leading}\u{3010}{mapped}\u{3011}{trailing}"));
            }
        }
        if trimmed != name {
            if let Some(mapped) = self.speakers.get(trimmed) {
                return Some(format!("{leading}{mapped}{trailing}"));
            }
            if let Some(mapped) = self.by_text.get(trimmed) {
                return Some(format!("{leading}{mapped}{trailing}"));
            }
        }
        None
    }

    fn resolve_text_no_pagefeed(&self, text: &str) -> Option<String> {
        if text.is_empty() {
            return None;
        }
        self.resolve_text_whole(text)
            .or_else(|| self.resolve_multiline(text))
    }

    fn resolve_multiline(&self, text: &str) -> Option<String> {
        if !text.contains('\n') {
            return None;
        }
        // Only perform per-line splitting when there are at least two non-empty lines;
        // single lines surrounded by newlines were already tried via trimmed lookup.
        let non_empty_lines = text.split('\n').filter(|line| !line.trim().is_empty()).count();
        if non_empty_lines < 2 {
            return None;
        }
        let mut changed = false;
        let mut lines = Vec::new();
        for line in text.split('\n') {
            if let Some(mapped) = self.resolve_text_whole(line) {
                changed = true;
                lines.push(mapped);
            } else {
                lines.push(line.to_owned());
            }
        }
        changed.then(|| lines.join("\n"))
    }

    fn resolve_text_whole(&self, text: &str) -> Option<String> {
        if text.is_empty() {
            return None;
        }
        if let Some(mapped) = self.by_text.get(text) {
            return Some(mapped.clone());
        }
        if let Some(mapped) = self.speakers.get(text) {
            return Some(mapped.clone());
        }
        if text.contains("\r\n") {
            let normalized = text.replace("\r\n", "\n");
            if let Some(mapped) = self.by_text.get(&normalized) {
                return Some(mapped.clone());
            }
            if let Some(mapped) = self.speakers.get(&normalized) {
                return Some(mapped.clone());
            }
        }
        let (leading, trimmed, trailing) = split_whitespace(text);
        if trimmed.is_empty() {
            return None;
        }
        if let Some(mapped) = self.resolve_trimmed_text(trimmed, trimmed != text) {
            return Some(format!("{leading}{mapped}{trailing}"));
        }
        None
    }

    fn resolve_trimmed_text(&self, trimmed: &str, check_direct: bool) -> Option<String> {
        if let Some(inner) = trimmed
            .strip_prefix('\u{3010}')
            .and_then(|rest| rest.strip_suffix('\u{3011}'))
        {
            if let Some(mapped) = self.speakers.get(inner) {
                return Some(format!("\u{3010}{mapped}\u{3011}"));
            }
        }
        if check_direct {
            if let Some(mapped) = self.by_text.get(trimmed) {
                return Some(mapped.clone());
            }
            if let Some(mapped) = self.speakers.get(trimmed) {
                return Some(mapped.clone());
            }
            if trimmed.contains("\r\n") {
                let normalized = trimmed.replace("\r\n", "\n");
                if let Some(mapped) = self.by_text.get(&normalized) {
                    return Some(mapped.clone());
                }
                if let Some(mapped) = self.speakers.get(&normalized) {
                    return Some(mapped.clone());
                }
            }
        }
        if let Some((open, inner, close)) = peel_outer_style_tag(trimmed) {
            if let Some(mapped) = self.resolve_text_whole(inner) {
                return Some(format!("{open}{mapped}{close}"));
            }
        }
        if let Some(stripped) = strip_bgi_ruby_tags(trimmed) {
            if let Some(mapped) = self.by_text.get(&stripped) {
                return Some(mapped.clone());
            }
            if stripped.contains("\r\n") {
                let normalized = stripped.replace("\r\n", "\n");
                if let Some(mapped) = self.by_text.get(&normalized) {
                    return Some(mapped.clone());
                }
            }
        }
        None
    }
}

fn split_whitespace(text: &str) -> (&str, &str, &str) {
    let trimmed_start = text.trim_start();
    let lead_len = text.len() - trimmed_start.len();
    let trimmed = trimmed_start.trim_end();
    let trail_start = lead_len + trimmed.len();
    (&text[..lead_len], trimmed, &text[trail_start..])
}

/// Classify a paired BGI formatting tag body (between `<` and `>`).
/// Returns `(tag_name, is_closing)` for paired style tags (`b`, `i`, `c`, `2x`, `fs`, `l`).
fn classify_paired_style_tag(body: &str) -> Option<(&'static str, bool)> {
    let lower = body.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix('/') {
        return match rest {
            "b" => Some(("b", true)),
            "i" => Some(("i", true)),
            "c" => Some(("c", true)),
            "2x" => Some(("2x", true)),
            "fs" => Some(("fs", true)),
            "l" => Some(("l", true)),
            _ => None,
        };
    }
    if lower == "b" {
        return Some(("b", false));
    }
    if lower == "i" {
        return Some(("i", false));
    }
    if lower == "2x" {
        return Some(("2x", false));
    }
    if lower == "l" {
        return Some(("l", false));
    }
    if lower == "c"
        || (lower.starts_with('c')
            && !lower.starts_with("cr")
            && lower
                .as_bytes()
                .get(1)
                .is_some_and(|b| b.is_ascii_whitespace() || b.is_ascii_hexdigit()))
    {
        return Some(("c", false));
    }
    if lower == "fs"
        || (lower.starts_with("fs")
            && lower
                .as_bytes()
                .get(2)
                .is_some_and(|b| b.is_ascii_whitespace() || b.is_ascii_digit() || *b == b'+' || *b == b'-'))
    {
        return Some(("fs", false));
    }
    None
}

/// Peels a single balanced outer BGI formatting tag pair such as `<c ff0000>...</c>`
/// or `<b>...</b>` while verifying nesting so `<b>a</b><b>b</b>` is never mis-peeled.
fn peel_outer_style_tag(s: &str) -> Option<(&str, &str, &str)> {
    if !s.starts_with('<') || !s.ends_with('>') {
        return None;
    }
    let open_end = s.find('>')?;
    if open_end <= 1 {
        return None;
    }
    let (tag, is_closing) = classify_paired_style_tag(&s[1..open_end])?;
    if is_closing {
        return None;
    }
    let close_len = tag.len() + 3; // "</" + tag + ">"
    if open_end + 1 + close_len > s.len() {
        return None;
    }
    let close_start = s.len() - close_len;
    let close_slice = &s[close_start..];
    if !close_slice.starts_with("</")
        || !close_slice.ends_with('>')
        || !close_slice[2..close_slice.len() - 1].eq_ignore_ascii_case(tag)
    {
        return None;
    }
    let inner = &s[open_end + 1..close_start];
    // Verify that the opening tag at index 0 stays open throughout `inner`.
    let mut depth = 1usize;
    let mut cursor = 0usize;
    let mut escaped = false;
    while let Some(rel) = inner[cursor..].find('<') {
        let tag_start = cursor + rel;
        let Some(rel_end) = inner[tag_start + 1..].find('>') else {
            break;
        };
        let tag_end = tag_start + 1 + rel_end;
        let body = &inner[tag_start + 1..tag_end];
        if escaped {
            escaped = false;
        } else if body == "/" {
            escaped = true;
        } else if let Some((inner_tag, closing)) = classify_paired_style_tag(body) {
            if inner_tag == tag {
                if closing {
                    depth -= 1;
                    if depth == 0 {
                        return None;
                    }
                } else {
                    depth += 1;
                }
            }
        }
        cursor = tag_end + 1;
    }
    (depth == 1).then_some((&s[..=open_end], inner, close_slice))
}

/// Strips inline BGI ruby tags (`<r ...>` / `</r>`) for fallback dictionary matching.
/// Aborts if the text contains timeline events (`<ev>`, `<t>`), link tags (`<l>`), or `</>`.
fn strip_bgi_ruby_tags(s: &str) -> Option<String> {
    if !s.contains('<') {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    let mut stripped_any = false;
    let mut cursor = 0usize;
    while let Some(rel) = s[cursor..].find('<') {
        let tag_start = cursor + rel;
        out.push_str(&s[cursor..tag_start]);
        let Some(rel_end) = s[tag_start + 1..].find('>') else {
            out.push_str(&s[tag_start..]);
            cursor = s.len();
            break;
        };
        let tag_end = tag_start + 1 + rel_end;
        let body = &s[tag_start + 1..tag_end];
        if body.is_empty() {
            out.push_str(&s[tag_start..=tag_end]);
            cursor = tag_end + 1;
            continue;
        }
        let lower = body.to_ascii_lowercase();
        if lower == "/"
            || lower.starts_with("ev")
            || lower.starts_with('t')
            || lower == "l"
            || lower == "/l"
        {
            return None;
        }
        let is_ruby_open = lower.starts_with('r') && !lower.starts_with("ruby");
        let is_ruby_close = lower == "/r";
        if is_ruby_open || is_ruby_close {
            stripped_any = true;
        } else {
            out.push_str(&s[tag_start..=tag_end]);
        }
        cursor = tag_end + 1;
    }
    if cursor < s.len() {
        out.push_str(&s[cursor..]);
    }
    stripped_any.then_some(out)
}

fn read_section(
    bytes: &[u8],
    pos: &mut usize,
    label: &str,
) -> Result<HashMap<String, String>> {
    if *pos + 4 > bytes.len() {
        return Err(EthornellError::Parse(format!(
            "RTXTTHK1 truncated reading {label} count"
        )));
    }
    let count =
        u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().expect("4-byte count")) as usize;
    *pos += 4;
    if count > MAX_SECTION_ENTRIES {
        return Err(EthornellError::Parse(format!(
            "RTXTTHK1 {label} entry count {count} exceeds limit"
        )));
    }
    let remaining_pairs = (bytes.len() - *pos) / 8;
    if count > remaining_pairs {
        return Err(EthornellError::Parse(format!(
            "RTXTTHK1 truncated reading {label} entries"
        )));
    }
    let mut map = HashMap::with_capacity(count);
    for index in 0..count {
        let key = read_utf8_string(bytes, pos, label, index)?;
        let value = read_utf8_string(bytes, pos, label, index)?;
        map.insert(key, value);
    }
    Ok(map)
}

fn read_utf8_string(bytes: &[u8], pos: &mut usize, label: &str, index: usize) -> Result<String> {
    if *pos + 4 > bytes.len() {
        return Err(EthornellError::Parse(format!(
            "RTXTTHK1 truncated reading {label}[{index}] length"
        )));
    }
    let len = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().expect("4-byte len")) as usize;
    *pos += 4;
    if len > MAX_STRING_BYTES {
        return Err(EthornellError::Parse(format!(
            "RTXTTHK1 {label}[{index}] exceeds string byte limit"
        )));
    }
    let end = pos.checked_add(len).ok_or_else(|| {
        EthornellError::Parse(format!("RTXTTHK1 offset overflow in {label}[{index}]"))
    })?;
    if end > bytes.len() {
        return Err(EthornellError::Parse(format!(
            "RTXTTHK1 {label}[{index}] extends past payload end"
        )));
    }
    let text = std::str::from_utf8(&bytes[*pos..end]).map_err(|err| {
        EthornellError::Parse(format!("RTXTTHK1 {label}[{index}] is invalid UTF-8: {err}"))
    })?;
    *pos = end;
    Ok(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_text_hook(
        font_priority: bool,
        speakers: &[(&str, &str)],
        by_id: &[(&str, &str)],
        by_text: &[(&str, &str)],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(TEXT_HOOK_MAGIC);
        out.extend_from_slice(&TEXT_HOOK_VERSION.to_le_bytes());
        let flags = if font_priority {
            TEXT_HOOK_FLAG_FONT_PRIORITY
        } else {
            0
        };
        out.extend_from_slice(&flags.to_le_bytes());
        for section in [speakers, by_id, by_text] {
            out.extend_from_slice(&(section.len() as u32).to_le_bytes());
            for &(key, val) in section {
                out.extend_from_slice(&(key.len() as u32).to_le_bytes());
                out.extend_from_slice(key.as_bytes());
                out.extend_from_slice(&(val.len() as u32).to_le_bytes());
                out.extend_from_slice(val.as_bytes());
            }
        }
        out
    }

    #[test]
    fn parses_and_resolves_text_and_speakers() {
        let payload = encode_text_hook(
            true,
            &[("Alice", "爱丽丝"), ("共有", "说话人译名")],
            &[("line_01", "按ID译文")],
            &[
                ("共有", "正文译名"),
                ("おはよう。", "早上好。"),
                ("一行目\n二行目", "第一行\n第二行"),
                ("<c ff0000>赤</c>", "<c ff0000>红</c>"),
                ("漢字のテスト", "汉字测试"),
            ],
        );
        let hook = TextHook::parse(&payload).expect("valid RTXTTHK1");
        assert!(hook.is_active());
        assert!(hook.font_priority());
        assert_eq!(hook.resolve_by_id("line_01"), Some("按ID译文"));

        // Precedence: resolve_text checks by_text before speakers; resolve_speaker checks speakers first.
        assert_eq!(hook.resolve_text("共有").as_deref(), Some("正文译名"));
        assert_eq!(hook.resolve_speaker("共有").as_deref(), Some("说话人译名"));

        // 【speaker】 wrapper & whitespace preservation.
        assert_eq!(hook.resolve_text("【Alice】").as_deref(), Some("【爱丽丝】"));
        assert_eq!(
            hook.resolve_text("　【Alice】\n").as_deref(),
            Some("　【爱丽丝】\n")
        );
        assert_eq!(
            hook.resolve_speaker("  【Alice】 ").as_deref(),
            Some("  【爱丽丝】 ")
        );
        assert_eq!(
            hook.resolve_text("　おはよう。\n").as_deref(),
            Some("　早上好。\n")
        );

        // Exact multiline & CRLF normalization.
        assert_eq!(
            hook.resolve_text("一行目\n二行目").as_deref(),
            Some("第一行\n第二行")
        );
        assert_eq!(
            hook.resolve_text("一行目\r\n二行目").as_deref(),
            Some("第一行\n第二行")
        );

        // Per-line fallback when combined with speaker or untranslated line.
        assert_eq!(
            hook.resolve_text("【Alice】\nおはよう。").as_deref(),
            Some("【爱丽丝】\n早上好。")
        );

        // Page-feed handling: exact full match first, then per-page preserving \x0c.
        assert_eq!(
            hook.resolve_text("\x0cおはよう。").as_deref(),
            Some("\x0c早上好。")
        );
        assert_eq!(
            hook.resolve_text("おはよう。\x0c【Alice】").as_deref(),
            Some("早上好。\x0c【爱丽丝】")
        );
        assert_eq!(hook.resolve_text("\x0c"), None);

        // Markup handling: exact match first, outer style tag preservation, ruby strip fallback.
        assert_eq!(
            hook.resolve_text("<c ff0000>赤</c>").as_deref(),
            Some("<c ff0000>红</c>")
        );
        assert_eq!(
            hook.resolve_text("<b><c 00ff00>おはよう。</c></b>").as_deref(),
            Some("<b><c 00ff00>早上好。</c></b>")
        );
        assert_eq!(
            hook.resolve_text("<Rかんじ>漢字</R>のテスト").as_deref(),
            Some("汉字测试")
        );
        // Must not strip if timeline events (<ev>/<t>) are present.
        assert_eq!(
            hook.resolve_text("<ev 1><Rかんじ>漢字</R>のテスト"),
            None
        );
        // Must not mis-peel adjacent sibling tags.
        assert_eq!(hook.resolve_text("<b>おはよう。</b><b>別</b>"), None);
        assert_eq!(hook.resolve_text("untouched"), None);
    }

    #[test]
    fn exact_page_feed_entry_takes_precedence_over_per_page_split() {
        let payload = encode_text_hook(
            false,
            &[],
            &[],
            &[
                ("\x0cおはよう。", "\x0c整页精确译文"),
                ("おはよう。", "单句译文"),
            ],
        );
        let hook = TextHook::parse(&payload).expect("valid RTXTTHK1");
        assert!(!hook.font_priority());
        assert_eq!(
            hook.resolve_text("\x0cおはよう。").as_deref(),
            Some("\x0c整页精确译文")
        );
    }

    #[test]
    fn rejects_invalid_rtxtthk1_payloads() {
        assert!(TextHook::parse(b"BADMAGIC").is_err());

        let mut wrong_version = encode_text_hook(true, &[], &[], &[]);
        wrong_version[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert!(TextHook::parse(&wrong_version).is_err());

        let mut trailing = encode_text_hook(false, &[], &[], &[]);
        trailing.push(0);
        assert!(TextHook::parse(&trailing).is_err());

        // Truncated section with huge forged count must error cleanly without OOM.
        let mut forged = encode_text_hook(false, &[], &[], &[]);
        forged[16..20].copy_from_slice(&2_000_000u32.to_le_bytes());
        assert!(TextHook::parse(&forged).is_err());

        // Invalid UTF-8 in key/value must error.
        let mut bad_utf8 = encode_text_hook(false, &[], &[], &[("ab", "cd")]);
        let last = bad_utf8.len() - 1;
        bad_utf8[last] = 0xff;
        assert!(TextHook::parse(&bad_utf8).is_err());

        // Empty valid table is inactive but preserves font_priority flag.
        let empty = encode_text_hook(true, &[], &[], &[]);
        let parsed = TextHook::parse(&empty).expect("empty valid table");
        assert!(!parsed.is_active());
        assert!(parsed.font_priority());
    }
}
