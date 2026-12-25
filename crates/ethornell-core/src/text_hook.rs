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
    by_id_scoped: HashMap<String, String>,
    by_id_basename: HashMap<String, Option<String>>,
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
        let (by_id_scoped, by_id_basename) = build_scoped_id_index(&by_id);
        Ok(Self {
            active,
            font_priority,
            speakers,
            by_id,
            by_id_scoped,
            by_id_basename,
            by_text,
        })
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn font_priority(&self) -> bool {
        self.font_priority
    }

    pub fn speakers_len(&self) -> usize {
        self.speakers.len()
    }

    pub fn by_id_len(&self) -> usize {
        self.by_id.len()
    }

    pub fn by_text_len(&self) -> usize {
        self.by_text.len()
    }

    pub fn by_id_entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.by_id.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn resolve_by_id(&self, id: &str) -> Option<&str> {
        if !self.active {
            return None;
        }
        self.by_id.get(id).map(String::as_str)
    }

    /// Collision-safe script-scoped `by_id` lookup.
    ///
    /// Matches ONLY script-qualified `<script>\0<id>` keys — never bare integer
    /// keys and never `.json` script paths — so single-file MTool sequential IDs
    /// cannot collide with BGI byte offsets.
    pub fn resolve_scoped_by_id(&self, script: &str, id: &str) -> Option<&str> {
        if !self.active || self.by_id_scoped.is_empty() {
            return None;
        }
        let script_candidates = script_name_candidates(script);
        if script_candidates.is_empty() {
            return None;
        }
        let id_candidates = id_key_candidates(id);
        if id_candidates.is_empty() {
            return None;
        }
        for script_cand in &script_candidates {
            for id_cand in &id_candidates {
                let exact_key = format!("{script_cand}\0{id_cand}");
                if let Some(mapped) = self.by_id.get(&exact_key) {
                    return Some(mapped.as_str());
                }
                let lower_key = format!(
                    "{}\0{}",
                    script_cand.to_ascii_lowercase(),
                    id_cand.to_ascii_lowercase()
                );
                if let Some(mapped) = self.by_id_scoped.get(&lower_key) {
                    return Some(mapped.as_str());
                }
            }
        }
        // Unambiguous basename fallback (only matches when no two distinct
        // script paths in `by_id` share the same basename + entry ID).
        if let Some(basename) = script_basename_lower(script) {
            for id_cand in &id_candidates {
                let base_key = format!("{basename}\0{}", id_cand.to_ascii_lowercase());
                if let Some(Some(mapped)) = self.by_id_basename.get(&base_key) {
                    return Some(mapped.as_str());
                }
            }
        }
        None
    }

    /// Provenance-aware display text lookup.
    ///
    /// When `script` and `id` are provided, checks script-qualified `by_id`
    /// keys first (never bare IDs or `.json`), then falls back to
    /// [`Self::resolve_text`].
    pub fn resolve_text_with_source(
        &self,
        script: Option<&str>,
        id: Option<&str>,
        text: &str,
    ) -> Option<String> {
        match id {
            Some(id) => self.resolve_text_with_sources(script, &[id], text),
            None => self.resolve_text(text),
        }
    }

    /// Provenance-aware display text lookup across prioritized entry IDs
    /// (e.g. exact string-pool offset first, then call-site opcode IP).
    pub fn resolve_text_with_sources(
        &self,
        script: Option<&str>,
        ids: &[&str],
        text: &str,
    ) -> Option<String> {
        if !self.active || text.is_empty() {
            return None;
        }
        if let Some(script_name) = script
            && !ids.is_empty()
            && !text.trim_matches(|c: char| (c as u32) < 0x20).is_empty()
        {
            for &id in ids {
                if let Some(mapped) = self.resolve_scoped_by_id(script_name, id) {
                    let prefix = leading_bgi_display_prefix(text);
                    if !prefix.is_empty() && !mapped.starts_with(prefix) {
                        return Some(format!("{prefix}{mapped}"));
                    }
                    return Some(mapped.to_owned());
                }
            }
        }
        self.resolve_text(text)
    }

    /// Provenance-aware speaker name lookup.
    ///
    /// Checks script-qualified `by_id` first (never bare IDs or `.json`), then
    /// falls back to [`Self::resolve_speaker`].
    pub fn resolve_speaker_with_source(
        &self,
        script: Option<&str>,
        id: Option<&str>,
        name: &str,
    ) -> Option<String> {
        match id {
            Some(id) => self.resolve_speaker_with_sources(script, &[id], name),
            None => self.resolve_speaker(name),
        }
    }

    /// Provenance-aware speaker name lookup across prioritized entry IDs.
    pub fn resolve_speaker_with_sources(
        &self,
        script: Option<&str>,
        ids: &[&str],
        name: &str,
    ) -> Option<String> {
        if !self.active || name.is_empty() {
            return None;
        }
        if let Some(script_name) = script && !ids.is_empty() {
            for &id in ids {
                if let Some(mapped) = self.resolve_scoped_by_id(script_name, id) {
                    return Some(mapped.to_owned());
                }
            }
        }
        self.resolve_speaker(name)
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

/// Extracts leading BGI display control bytes (`< 0x20` excluding `\n`/`\r`/`\t`,
/// e.g. `\x0c` page-feed or `\x03`..`\x08` indent markers) and any leading
/// `<mxfs ...>` font-size directive so `by_id` replacements preserve them.
fn leading_bgi_display_prefix(text: &str) -> &str {
    let mut cursor = 0usize;
    while cursor < text.len() {
        let rest = &text[cursor..];
        let mut chars = rest.chars();
        if let Some(c) = chars.next()
            && (c as u32) < 0x20
            && c != '\n'
            && c != '\r'
            && c != '\t'
        {
            cursor += c.len_utf8();
            continue;
        }
        if let Some(after) = rest.strip_prefix("<mxfs ")
            && let Some(end) = after.find('>')
        {
            cursor += "<mxfs ".len() + end + 1;
            continue;
        }
        break;
    }
    &text[..cursor]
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

fn normalize_script_path(script: &str) -> String {
    let mut normalized = script.trim().replace('\\', "/");
    while let Some(rest) = normalized
        .strip_prefix("./")
        .or_else(|| normalized.strip_prefix('/'))
    {
        normalized = rest.to_owned();
    }
    normalized
}

fn is_disallowed_script_path(path: &str) -> bool {
    path.is_empty() || path.to_ascii_lowercase().ends_with(".json")
}

fn push_unique_candidate(out: &mut Vec<String>, candidate: String) {
    if !is_disallowed_script_path(&candidate) && !out.iter().any(|existing| existing == &candidate) {
        out.push(candidate);
    }
}

fn script_name_candidates(script: &str) -> Vec<String> {
    let normalized = normalize_script_path(script);
    if is_disallowed_script_path(&normalized) {
        return Vec::new();
    }
    let mut out = Vec::new();
    push_unique_candidate(&mut out, normalized.clone());
    push_unique_candidate(&mut out, normalized.to_ascii_lowercase());

    if let Some((archive, raw_entry)) = normalized.rsplit_once(':') {
        let entry = normalize_script_path(raw_entry);
        if !is_disallowed_script_path(&entry) {
            push_unique_candidate(&mut out, entry.clone());
            push_unique_candidate(&mut out, entry.to_ascii_lowercase());
            let archive_norm = normalize_script_path(archive);
            if !archive_norm.is_empty() {
                let archive_path = format!("{archive_norm}/{entry}");
                push_unique_candidate(&mut out, archive_path.clone());
                push_unique_candidate(&mut out, archive_path.to_ascii_lowercase());
                if let Some((stem, _)) = archive_norm.rsplit_once('.')
                    && !stem.is_empty()
                {
                    let stem_path = format!("{stem}/{entry}");
                    push_unique_candidate(&mut out, stem_path.clone());
                    push_unique_candidate(&mut out, stem_path.to_ascii_lowercase());
                }
            }
            if let Some((_, basename)) = entry.rsplit_once('/') {
                push_unique_candidate(&mut out, basename.to_owned());
                push_unique_candidate(&mut out, basename.to_ascii_lowercase());
            }
        }
    } else if let Some((_, basename)) = normalized.rsplit_once('/') {
        push_unique_candidate(&mut out, basename.to_owned());
        push_unique_candidate(&mut out, basename.to_ascii_lowercase());
    }
    out
}

fn script_basename_lower(script: &str) -> Option<String> {
    let normalized = normalize_script_path(script);
    if is_disallowed_script_path(&normalized) {
        return None;
    }
    let tail = normalized
        .rsplit_once(':')
        .map(|(_, entry)| entry)
        .unwrap_or(&normalized);
    let tail = normalize_script_path(tail);
    let basename = tail.rsplit_once('/').map(|(_, name)| name).unwrap_or(&tail);
    if is_disallowed_script_path(basename) {
        None
    } else {
        Some(basename.to_ascii_lowercase())
    }
}

fn parse_offset_id(id: &str) -> Option<u64> {
    let trimmed = id.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        if !hex.is_empty() {
            return u64::from_str_radix(hex, 16).ok();
        }
        return None;
    }
    if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return trimmed.parse::<u64>().ok();
    }
    None
}

fn id_key_candidates(id: &str) -> Vec<String> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut push = |cand: String| {
        if !cand.is_empty() && !out.iter().any(|existing| existing == &cand) {
            out.push(cand);
        }
    };
    push(trimmed.to_owned());
    push(trimmed.to_ascii_lowercase());
    if let Some(value) = parse_offset_id(trimmed) {
        push(value.to_string());
        push(format!("0x{value:x}"));
        push(format!("0x{value:08x}"));
    }
    out
}

fn build_scoped_id_index(
    by_id: &HashMap<String, String>,
) -> (HashMap<String, String>, HashMap<String, Option<String>>) {
    let mut scoped = HashMap::new();
    let mut basename_index: HashMap<String, Option<String>> = HashMap::new();
    let mut basename_owner: HashMap<String, String> = HashMap::new();

    // Sort keys so duplicate normalization ties are deterministic.
    let mut keys: Vec<&String> = by_id.keys().collect();
    keys.sort();
    for key in keys {
        let Some((raw_script, raw_id)) = key.split_once('\0') else {
            continue;
        };
        let norm_script = normalize_script_path(raw_script);
        if is_disallowed_script_path(&norm_script) {
            continue;
        }
        let norm_script_lower = norm_script.to_ascii_lowercase();
        let norm_id_raw = raw_id.trim().to_ascii_lowercase();
        if norm_id_raw.is_empty() {
            continue;
        }
        let value = &by_id[key];
        let mut id_forms = vec![norm_id_raw.clone()];
        if let Some(num) = parse_offset_id(&norm_id_raw) {
            for form in [num.to_string(), format!("0x{num:x}")] {
                if !id_forms.iter().any(|existing| existing == &form) {
                    id_forms.push(form);
                }
            }
        }
        let base_opt = script_basename_lower(&norm_script);
        for id_form in id_forms {
            let scoped_key = format!("{norm_script_lower}\0{id_form}");
            scoped.entry(scoped_key).or_insert_with(|| value.clone());
            if let Some(ref base) = base_opt {
                let base_key = format!("{base}\0{id_form}");
                match basename_owner.get(&base_key) {
                    None => {
                        basename_owner.insert(base_key.clone(), norm_script_lower.clone());
                        basename_index.insert(base_key, Some(value.clone()));
                    }
                    Some(prev_script) if prev_script != &norm_script_lower => {
                        basename_index.insert(base_key, None);
                    }
                    Some(_) => {}
                }
            }
        }
    }
    (scoped, basename_index)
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
        let key = read_utf8_string(bytes, pos, label, index, "key")?;
        let value = read_utf8_string(bytes, pos, label, index, "value")?;
        map.insert(key, value);
    }
    Ok(map)
}

fn read_utf8_string(
    bytes: &[u8],
    pos: &mut usize,
    label: &str,
    index: usize,
    field: &str,
) -> Result<String> {
    if *pos + 4 > bytes.len() {
        return Err(EthornellError::Parse(format!(
            "RTXTTHK1 truncated reading {label}[{index}] {field} length"
        )));
    }
    let len = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().expect("4-byte len")) as usize;
    *pos += 4;
    if len > MAX_STRING_BYTES {
        return Err(EthornellError::Parse(format!(
            "RTXTTHK1 {label}[{index}] {field} exceeds string byte limit"
        )));
    }
    let end = pos.checked_add(len).ok_or_else(|| {
        EthornellError::Parse(format!(
            "RTXTTHK1 offset overflow in {label}[{index}] {field}"
        ))
    })?;
    if end > bytes.len() {
        return Err(EthornellError::Parse(format!(
            "RTXTTHK1 {label}[{index}] {field} extends past payload end"
        )));
    }
    let text = std::str::from_utf8(&bytes[*pos..end]).map_err(|err| {
        EthornellError::Parse(format!(
            "RTXTTHK1 {label}[{index}] {field} is invalid UTF-8: {err}"
        ))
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
        let assert_prefixed_err = |bytes: &[u8], expected_substr: &str| {
            let err = TextHook::parse(bytes)
                .expect_err("invalid RTXTTHK1 payload must fail fast")
                .to_string();
            assert!(
                err.contains("RTXTTHK1"),
                "error must carry RTXTTHK1 prefix: {err}"
            );
            assert!(
                err.contains(expected_substr),
                "expected {expected_substr:?} in {err:?}"
            );
        };

        // 0-byte and short payloads.
        assert_prefixed_err(&[], "payload size 0 is out of bounds");
        assert_prefixed_err(b"BADMAGIC", "payload size 8 is out of bounds");

        // 28-byte payload with bad magic.
        let mut bad_magic = encode_text_hook(false, &[], &[], &[]);
        bad_magic[0..8].copy_from_slice(b"BADMAGIC");
        assert_prefixed_err(&bad_magic, "invalid magic");

        // Unsupported version.
        let mut wrong_version = encode_text_hook(true, &[], &[], &[]);
        wrong_version[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert_prefixed_err(&wrong_version, "unsupported version 2");

        // Trailing garbage bytes.
        let mut trailing = encode_text_hook(false, &[], &[], &[]);
        trailing.push(0);
        assert_prefixed_err(&trailing, "trailing bytes");

        // Truncated section with huge forged count (exceeds MAX_SECTION_ENTRIES).
        let mut too_many = encode_text_hook(false, &[], &[], &[]);
        too_many[16..20].copy_from_slice(&2_000_001u32.to_le_bytes());
        assert_prefixed_err(&too_many, "speakers entry count 2000001 exceeds limit");

        // Truncated section entries (forged count within limit).
        let mut forged = encode_text_hook(false, &[], &[], &[]);
        forged[16..20].copy_from_slice(&100u32.to_le_bytes());
        assert_prefixed_err(&forged, "truncated reading speakers entries");

        // Truncated reading section count (cut before by_text count).
        let mut truncated_section = encode_text_hook(false, &[("a", "b")], &[], &[]);
        truncated_section.truncate(truncated_section.len() - 2);
        assert_prefixed_err(&truncated_section, "truncated reading by_text count");

        // String length exceeding MAX_STRING_BYTES.
        let mut huge_str = encode_text_hook(false, &[], &[], &[("ab", "cd")]);
        // speakers count(4) + by_id count(4) + by_text count(4) = 12 bytes after 16-byte header
        huge_str[28..32].copy_from_slice(&(MAX_STRING_BYTES as u32 + 1).to_le_bytes());
        assert_prefixed_err(&huge_str, "by_text[0] key exceeds string byte limit");

        // String extending past payload end.
        let mut past_end = encode_text_hook(false, &[], &[], &[("ab", "cd")]);
        past_end.pop();
        assert_prefixed_err(&past_end, "by_text[0] value extends past payload end");

        // Invalid UTF-8 in key vs value must be distinguished.
        let mut bad_utf8_key = encode_text_hook(false, &[], &[], &[("ab", "cd")]);
        bad_utf8_key[32] = 0xff;
        assert_prefixed_err(&bad_utf8_key, "by_text[0] key is invalid UTF-8");

        let mut bad_utf8_val = encode_text_hook(false, &[], &[], &[("ab", "cd")]);
        let last = bad_utf8_val.len() - 1;
        bad_utf8_val[last] = 0xff;
        assert_prefixed_err(&bad_utf8_val, "by_text[0] value is invalid UTF-8");

        // Empty valid table is inactive but preserves font_priority flag.
        let empty = encode_text_hook(true, &[], &[], &[]);
        let parsed = TextHook::parse(&empty).expect("empty valid table");
        assert!(!parsed.is_active());
        assert!(parsed.font_priority());
    }

    #[test]
    fn scoped_by_id_disambiguates_and_prevents_mtool_collisions() {
        let payload = encode_text_hook(
            true,
            &[("アリス", "爱丽丝（全局）")],
            &[
                // Bare MTool sequential IDs MUST NEVER collide with script-scoped lookups!
                ("1", "MTool错位句1"),
                ("64", "MTool错位句64"),
                ("ManualTransFile.json\01", "MTool JSON 错位"),
                // Script-scoped BGI entries (identical JP text "……" at two offsets, empty by_text!).
                ("data01000.arc:00_01\064", "（沉默片刻）"),
                ("00_01\00x0080", "（欲言又止）"),
                ("scripts\\00_02\00x100", "来自子目录的译文"),
                ("00_01\00x200", "爱丽丝（首章）"),
                // Ambiguous basename across two scripts must NOT leak across scripts.
                ("ch1/common\0512", "第一章通用"),
                ("ch2/common\0512", "第二章通用"),
            ],
            &[],
        );
        let hook = TextHook::parse(&payload).expect("valid RTXTTHK1");

        // Exact & normalized archive:entry matching with decimal + hex interop.
        assert_eq!(
            hook.resolve_text_with_source(Some("data01000.arc:00_01"), Some("64"), "……")
                .as_deref(),
            Some("（沉默片刻）")
        );
        assert_eq!(
            hook.resolve_text_with_source(Some("data01000.arc:00_01"), Some("0x40"), "……")
                .as_deref(),
            Some("（沉默片刻）")
        );
        assert_eq!(
            hook.resolve_text_with_source(Some("data01000.arc:00_01"), Some("128"), "……")
                .as_deref(),
            Some("（欲言又止）")
        );
        // Preserves leading BGI page-feed \x0c when by_id translation omits it.
        assert_eq!(
            hook.resolve_text_with_source(Some("data01000.arc:00_01"), Some("128"), "\x0c……")
                .as_deref(),
            Some("\x0c（欲言又止）")
        );
        // Lone page-feed control string is never replaced by by_id.
        assert_eq!(
            hook.resolve_text_with_source(Some("data01000.arc:00_01"), Some("128"), "\x0c"),
            None
        );

        // Unambiguous basename fallback matches extractor subdir prefix.
        assert_eq!(
            hook.resolve_text_with_source(Some("data01000.arc:00_02"), Some("256"), "原文")
                .as_deref(),
            Some("来自子目录的译文")
        );

        // Priority order: string offset (first ID) wins over opcode IP (second ID).
        assert_eq!(
            hook.resolve_text_with_sources(
                Some("data01000.arc:00_01"),
                &["64", "128"],
                "……"
            )
            .as_deref(),
            Some("（沉默片刻）")
        );
        // Falls back to second ID (e.g. opcode IP) when string offset misses.
        assert_eq!(
            hook.resolve_text_with_sources(
                Some("data01000.arc:00_01"),
                &["9999", "128"],
                "……"
            )
            .as_deref(),
            Some("（欲言又止）")
        );

        // Speaker scoped by_id overrides global speakers table; miss falls back to speakers.
        assert_eq!(
            hook.resolve_speaker_with_source(Some("data01000.arc:00_01"), Some("512"), "アリス")
                .as_deref(),
            Some("爱丽丝（首章）")
        );
        assert_eq!(
            hook.resolve_speaker_with_source(Some("data01000.arc:00_01"), Some("999"), "アリス")
                .as_deref(),
            Some("爱丽丝（全局）")
        );

        // Collision safety: bare MTool IDs ("1", "64") and ".json" MUST NEVER match!
        assert_eq!(
            hook.resolve_text_with_source(Some("data01000.arc:other_script"), Some("1"), "原文"),
            None
        );
        assert_eq!(
            hook.resolve_text_with_source(Some("data01000.arc:other_script"), Some("64"), "原文"),
            None
        );
        assert_eq!(
            hook.resolve_text_with_source(Some("ManualTransFile.json"), Some("1"), "原文"),
            None
        );
        // Ambiguous basename does not match unrelated path, only exact paths.
        assert_eq!(
            hook.resolve_text_with_source(Some("data01000.arc:common"), Some("512"), "原文"),
            None
        );
        assert_eq!(
            hook.resolve_text_with_source(Some("ch1/common"), Some("512"), "原文")
                .as_deref(),
            Some("第一章通用")
        );
        assert_eq!(
            hook.resolve_text_with_source(Some("ch2/common"), Some("512"), "原文")
                .as_deref(),
            Some("第二章通用")
        );

        // Leading BGI display controls (\x03 indent, <mxfs N> font size) are
        // preserved when by_id translates the body string.
        assert_eq!(
            hook.resolve_text_with_source(
                Some("data01000.arc:00_01"),
                Some("64"),
                "\x04<mxfs 24>……"
            )
            .as_deref(),
            Some("\x04<mxfs 24>（沉默片刻）")
        );
    }
}
