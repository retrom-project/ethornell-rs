//! Explicit game code pages shared by desktop and hosted runtimes.

use crate::file_policy::FilePolicy;
use chardetng::EncodingDetector;
use encoding_rs::{BIG5, Encoding, GBK, SHIFT_JIS, UTF_8};
use ethornell_archive::ResourceManager;
use ethornell_core::{EthornellError, Result};
use ethornell_script::sjis_tunnel::SjisTunnelTable;
use std::{collections::BTreeSet, io, path::Path, sync::Arc};

const CONFIG_FILE: &str = "config.toml";
const SJIS_TUNNEL_FILE: &str = "sjis_ext.bin";
const MAX_SJIS_TUNNEL_BYTES: u64 = 65_536;
const MAX_PROBES: usize = 24;
const MAX_INSPECTED: usize = 256;
const MAX_RESOURCE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_READ_BYTES: u64 = 12 * 1024 * 1024;
const MAX_SCRIPT_SAMPLE_BYTES: usize = 2048;
const MAX_SAMPLE_BYTES: usize = 16 * 1024;
const MIN_NON_ASCII_BYTES: usize = 64;
const BCS_MAGIC: &[u8] = b"BurikoCompiledScriptVer1.00\0";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextEncoding {
    #[default]
    ShiftJis,
    Gbk,
    Big5,
    Utf8,
    Auto,
}

impl std::str::FromStr for TextEncoding {
    type Err = String;

    fn from_str(label: &str) -> std::result::Result<Self, Self::Err> {
        match label.trim().to_ascii_lowercase().as_str() {
            "shift_jis" | "shift-jis" | "sjis" | "cp932" => Ok(Self::ShiftJis),
            "gbk" | "cp936" | "windows-936" => Ok(Self::Gbk),
            "big5" | "big-5" | "cp950" | "windows-950" => Ok(Self::Big5),
            "utf8" | "utf-8" => Ok(Self::Utf8),
            "auto" => Ok(Self::Auto),
            _ => Err(format!(
                "unsupported text encoding {label:?}; use sjis, gbk, big5, utf8 or auto"
            )),
        }
    }
}

impl TextEncoding {
    fn resolve_explicit(self) -> &'static Encoding {
        match self {
            Self::ShiftJis | Self::Auto => SHIFT_JIS,
            Self::Gbk => GBK,
            Self::Big5 => BIG5,
            Self::Utf8 => UTF_8,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn resolve(self, manager: &ResourceManager) -> &'static Encoding {
        self.resolve_with_policy(manager, None, None)
    }

    pub(crate) fn resolve_with_policy(
        self,
        manager: &ResourceManager,
        policy: Option<&FilePolicy>,
        sjis_tunnel: Option<&SjisTunnelTable>,
    ) -> &'static Encoding {
        match self {
            Self::Auto => select_with_policy(manager, policy, sjis_tunnel, None),
            other => other.resolve_explicit(),
        }
    }

    pub(crate) fn from_encoding(encoding: &'static Encoding) -> Self {
        if encoding == GBK {
            Self::Gbk
        } else if encoding == BIG5 {
            Self::Big5
        } else if encoding == UTF_8 {
            Self::Utf8
        } else {
            Self::ShiftJis
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct GameEncodings {
    pub system_nls: TextEncoding,
    pub nls: Option<TextEncoding>,
    pub sjis_tunnel: Option<Arc<SjisTunnelTable>>,
}

impl GameEncodings {
    pub(crate) fn read(root: &Path) -> Result<Self> {
        Self::from_file(std::fs::read(root.join(CONFIG_FILE)))
    }

    pub(crate) fn from_file(file: io::Result<Vec<u8>>) -> Result<Self> {
        let bytes = match file {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error.into()),
        };
        let invalid = |message: String| EthornellError::Parse(format!("{CONFIG_FILE}: {message}"));
        let text = std::str::from_utf8(&bytes).map_err(|error| invalid(error.to_string()))?;
        let document = text
            .trim_start_matches('\u{feff}')
            .parse::<toml_edit::DocumentMut>()
            .map_err(|error| invalid(error.to_string()))?;
        let Some(game) = document.get("game") else {
            return Ok(Self::default());
        };
        let game = game
            .as_table_like()
            .ok_or_else(|| invalid("game must be a table".into()))?;
        let read_encoding = |key: &str| -> Result<Option<TextEncoding>> {
            game.get(key)
                .map(|item| {
                    let parsed: TextEncoding = item
                        .as_str()
                        .ok_or_else(|| invalid(format!("game.{key} must be a string")))?
                        .parse()
                        .map_err(|error| invalid(format!("game.{key}: {error}")))?;
                    if parsed == TextEncoding::Auto {
                        return Err(invalid(format!(
                            "game.{key}: explicit encoding required; use sjis, gbk or utf8"
                        )));
                    }
                    Ok(parsed)
                })
                .transpose()
        };
        Ok(Self {
            system_nls: read_encoding("system_nls")?.unwrap_or_default(),
            nls: read_encoding("nls")?,
            sjis_tunnel: None,
        })
    }

    pub(crate) fn with_desktop_override(mut self, encoding: Option<TextEncoding>) -> Result<Self> {
        let legacy = std::env::var("ETHORNELL_TEXT_ENCODING").ok();
        self.nls = match encoding {
            Some(encoding) => Some(encoding),
            None => match legacy.as_deref() {
                Some(label) => Some(label.parse().map_err(|error| {
                    EthornellError::Parse(format!("ETHORNELL_TEXT_ENCODING: {error}"))
                })?),
                None => self.nls,
            },
        };
        Ok(self)
    }

    pub(crate) fn load_sjis_tunnel(
        mut self,
        manager: &ResourceManager,
        policy: Option<&FilePolicy>,
    ) -> Self {
        if let Some(table) = load_sjis_tunnel_table(manager, policy) {
            tracing::info!(
                entries = table.len(),
                "loaded Shift-JIS tunnel table (sjis_ext.bin)"
            );
            self.sjis_tunnel = Some(Arc::new(table));
        }
        self
    }

    pub(crate) fn system(&self) -> &'static Encoding {
        self.system_nls.resolve_explicit()
    }

    pub(crate) fn scenario(&self) -> &'static Encoding {
        self.nls.unwrap_or(self.system_nls).resolve_explicit()
    }

    pub(crate) fn resolve_auto(
        mut self,
        manager: &ResourceManager,
        policy: Option<&FilePolicy>,
    ) -> Self {
        if self.sjis_tunnel.is_none() {
            self = self.load_sjis_tunnel(manager, policy);
        }
        if self.nls == Some(TextEncoding::Auto) {
            self.nls = Some(TextEncoding::from_encoding(select_with_policy(
                manager,
                policy,
                self.sjis_tunnel.as_deref(),
                None,
            )));
        }
        self
    }

    pub(crate) fn open_game(&self, root: &Path) -> Result<ethornell_archive::ResourceManager> {
        ethornell_archive::ResourceManager::open_game_with_encoding(
            root,
            ethornell_archive::ResourceBudget::default(),
            self.system(),
        )
    }

    pub(crate) fn use_cjk_font(&self) -> bool {
        self.system() != SHIFT_JIS || self.scenario() != SHIFT_JIS || self.sjis_tunnel.is_some()
    }

    pub(crate) fn configure_vm(&self, vm: &mut ethornell_vm::Vm) {
        vm.set_game_encodings(self.system(), self.scenario());
        vm.set_graph_text_encoding(self.scenario());
        vm.set_sjis_tunnel(self.sjis_tunnel.clone());
    }
}

fn load_sjis_tunnel_table(
    manager: &ResourceManager,
    policy: Option<&FilePolicy>,
) -> Option<SjisTunnelTable> {
    if let Some(entry) = manager.find(SJIS_TUNNEL_FILE)
        && manager.is_overlay_entry(&entry)
        && entry.packed_size <= MAX_SJIS_TUNNEL_BYTES
        && let Ok(bytes) = manager.read_by_entry_raw(&entry)
        && let Some(table) = SjisTunnelTable::from_utf16le_bytes(&bytes)
    {
        return Some(table);
    }

    if let Some(policy) = policy {
        if let Ok(bytes) = policy.read_resource(SJIS_TUNNEL_FILE, MAX_SJIS_TUNNEL_BYTES)
            && let Some(table) = SjisTunnelTable::from_utf16le_bytes(&bytes)
        {
            return Some(table);
        }
        return None;
    }

    let root = &manager.archives().root;
    let exact = root.join(SJIS_TUNNEL_FILE);
    if let Ok(meta) = std::fs::metadata(&exact)
        && meta.is_file()
        && meta.len() <= MAX_SJIS_TUNNEL_BYTES
        && let Ok(bytes) = std::fs::read(&exact)
        && let Some(table) = SjisTunnelTable::from_utf16le_bytes(&bytes)
    {
        return Some(table);
    }
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().eq_ignore_ascii_case(SJIS_TUNNEL_FILE)
                && let Ok(meta) = entry.metadata()
                && meta.is_file()
                && meta.len() <= MAX_SJIS_TUNNEL_BYTES
                && let Ok(bytes) = std::fs::read(entry.path())
                && let Some(table) = SjisTunnelTable::from_utf16le_bytes(&bytes)
            {
                return Some(table);
            }
        }
    }
    None
}

fn is_scenario_archive_name(archive_lower: &str) -> bool {
    archive_lower.starts_with("data01")
        || archive_lower.contains("script")
        || archive_lower.contains("scenario")
}

fn is_non_scenario_archive_name(archive_lower: &str) -> bool {
    archive_lower == "sysgrp.arc"
        || archive_lower == "sysprg.arc"
        || archive_lower == "system.arc"
        || archive_lower.starts_with("data02")
        || archive_lower.starts_with("data03")
        || archive_lower.starts_with("data04")
        || archive_lower.starts_with("data05")
        || archive_lower.starts_with("data06")
        || archive_lower.starts_with("data07")
        || archive_lower.starts_with("data08")
        || archive_lower.starts_with("data09")
        || archive_lower.contains("cg")
        || archive_lower.contains("grp")
        || archive_lower.contains("voice")
        || archive_lower.contains("bgm")
        || archive_lower.contains("sound")
}

fn has_excluded_script_extension(name_lower: &str) -> bool {
    const EXCLUDED: &[&str] = &[
        "._bp", ".arc", ".gdb", ".hvl", ".ogg", ".wav", ".mp3", ".mpg", ".mpeg", ".wmv", ".mp4",
        ".png", ".jpg", ".jpeg", ".bmp", ".ttf", ".otf", ".ttc", ".dll", ".exe", ".bin", ".toml",
        ".txt", ".ini", ".cfg", ".dat", ".log", ".bat", ".ico", ".url", ".pdf", ".html", ".htm",
        ".chm", ".zip", ".rar", ".7z", ".sud", ".sav", ".cad",
    ];
    EXCLUDED.iter().any(|ext| name_lower.ends_with(ext))
}

fn is_predominantly_utf8(sample: &[u8]) -> bool {
    if sample.is_ascii() {
        return false;
    }
    if std::str::from_utf8(sample).is_ok() {
        return true;
    }
    let mut valid_utf8_bytes = 0usize;
    let mut invalid_utf8_bytes = 0usize;
    for line in sample.split(|byte| *byte == b'\n') {
        if line.is_ascii() {
            continue;
        }
        let non_ascii = line.iter().filter(|byte| **byte >= 0x80).count();
        match std::str::from_utf8(line) {
            Ok(text) => {
                // Require at least one 3-byte+ Unicode character (CJK / fullwidth
                // punctuation) so accidental 2-byte Shift-JIS/GBK sequences do not
                // count as UTF-8 evidence.
                if text.chars().any(|ch| ch >= '\u{0800}') {
                    valid_utf8_bytes += non_ascii;
                }
            }
            Err(_) => {
                invalid_utf8_bytes += non_ascii;
            }
        }
    }
    valid_utf8_bytes >= 24 && valid_utf8_bytes >= invalid_utf8_bytes.saturating_mul(3)
}

fn is_decisive_sample(sample: &[u8], sjis_tunnel: Option<&SjisTunnelTable>) -> bool {
    if sample.is_empty() {
        return false;
    }
    if is_predominantly_utf8(sample) {
        return true;
    }
    if sjis_tunnel.is_some_and(|tunnel| tunnel.contains_tunnel_pairs(sample)) {
        return true;
    }
    sample.iter().filter(|byte| **byte >= 0x80).count() >= MIN_NON_ASCII_BYTES
}

#[allow(dead_code)]
pub(crate) fn select(manager: &ResourceManager, label: Option<&str>) -> &'static Encoding {
    select_with_policy(manager, None, None, label)
}

pub(crate) fn select_with_policy(
    manager: &ResourceManager,
    policy: Option<&FilePolicy>,
    sjis_tunnel: Option<&SjisTunnelTable>,
    label: Option<&str>,
) -> &'static Encoding {
    if let Some(label) = label {
        let encoding = match label.trim().to_ascii_lowercase().as_str() {
            "gbk" | "cp936" | "windows-936" => Some(GBK),
            "big5" | "big-5" | "cp950" | "windows-950" => Some(BIG5),
            "shift_jis" | "shift-jis" | "sjis" | "cp932" => Some(SHIFT_JIS),
            "utf8" | "utf-8" => Some(UTF_8),
            "" | "auto" => None,
            _ => {
                tracing::warn!(%label, "unsupported ETHORNELL_TEXT_ENCODING; detecting the text encoding");
                None
            }
        };
        if let Some(encoding) = encoding {
            tracing::info!(
                encoding = encoding.name(),
                source = "explicit",
                "game display text encoding configured"
            );
            return encoding;
        }
    }

    let all_entries = manager.list();
    let scenario_entry_names: BTreeSet<String> = all_entries
        .iter()
        .filter(|entry| {
            let archive = entry
                .archive_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase();
            is_scenario_archive_name(&archive)
        })
        .map(|entry| entry.entry_name.to_ascii_lowercase())
        .collect();
    let non_scenario_entry_names: BTreeSet<String> = all_entries
        .iter()
        .filter(|entry| {
            let archive = entry
                .archive_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase();
            is_non_scenario_archive_name(&archive)
        })
        .map(|entry| entry.entry_name.to_ascii_lowercase())
        .filter(|name| !scenario_entry_names.contains(name))
        .collect();

    let mut overlay_candidates = Vec::new();
    let mut base_candidates = Vec::new();
    for entry in all_entries {
        let name_lower = entry.entry_name.to_ascii_lowercase();
        let archive = entry
            .archive_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        if has_excluded_script_extension(&name_lower)
            || archive.eq_ignore_ascii_case("sysgrp.arc")
            || archive.eq_ignore_ascii_case("sysprg.arc")
            || archive.eq_ignore_ascii_case("system.arc")
            || entry.packed_size > MAX_RESOURCE_BYTES
        {
            continue;
        }
        if manager.is_overlay_entry(&entry) {
            overlay_candidates.push(entry);
        } else {
            base_candidates.push(entry);
        }
    }

    overlay_candidates.sort_by_cached_key(|entry| {
        let archive = entry
            .archive_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        let entry_lower = entry.entry_name.to_ascii_lowercase();
        let rank: u8 = if is_scenario_archive_name(&archive)
            || scenario_entry_names.contains(&entry_lower)
        {
            0
        } else if non_scenario_entry_names.contains(&entry_lower) {
            2
        } else {
            1
        };
        (rank, archive, entry_lower)
    });

    base_candidates.sort_by_cached_key(|entry| {
        let archive = entry
            .archive_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        let entry_lower = entry.entry_name.to_ascii_lowercase();
        let rank: u8 = if is_scenario_archive_name(&archive) {
            0
        } else if is_non_scenario_archive_name(&archive) {
            2
        } else {
            1
        };
        (rank, archive, entry_lower)
    });

    let mut sample = Vec::new();
    let mut bcs_probes = 0usize;
    let mut read_bytes = 0u64;

    // Tier 1: Active `.retrom/` overlay scripts (loose or overlay `.arc`).
    probe_archive_entries(
        manager,
        &overlay_candidates,
        &mut sample,
        &mut bcs_probes,
        &mut read_bytes,
    );
    if is_decisive_sample(&sample, sjis_tunnel) {
        let encoding = detect_sample(&sample, sjis_tunnel);
        tracing::info!(
            encoding = encoding.name(),
            source = "auto-overlay",
            sample_bytes = sample.len(),
            probes = bcs_probes,
            "game display text encoding configured"
        );
        return encoding;
    }

    // Tier 2: Root-level loose BCS files (which natively shadow `data01*.arc`).
    let mut root_sample = Vec::new();
    let mut root_probes = 0usize;
    probe_root_loose_scripts(
        manager,
        policy,
        &scenario_entry_names,
        &non_scenario_entry_names,
        &mut root_sample,
        &mut root_probes,
        &mut read_bytes,
    );
    if is_decisive_sample(&root_sample, sjis_tunnel) {
        let encoding = detect_sample(&root_sample, sjis_tunnel);
        tracing::info!(
            encoding = encoding.name(),
            source = "auto-loose",
            sample_bytes = root_sample.len(),
            probes = root_probes,
            "game display text encoding configured"
        );
        return encoding;
    }
    if sample.is_empty() {
        sample = root_sample;
        bcs_probes += root_probes;
    }

    // Tier 3: Base `.arc` scenario archives.
    probe_archive_entries(
        manager,
        &base_candidates,
        &mut sample,
        &mut bcs_probes,
        &mut read_bytes,
    );
    let encoding = detect_sample(&sample, sjis_tunnel);
    tracing::info!(
        encoding = encoding.name(),
        source = "auto",
        sample_bytes = sample.len(),
        probes = bcs_probes,
        "game display text encoding configured"
    );
    encoding
}

fn probe_archive_entries(
    manager: &ResourceManager,
    candidates: &[ethornell_archive::ResourceEntry],
    sample: &mut Vec<u8>,
    bcs_probes: &mut usize,
    read_bytes: &mut u64,
) {
    let mut inspected = 0usize;
    for entry in candidates {
        if *bcs_probes >= MAX_PROBES
            || inspected >= MAX_INSPECTED
            || sample.len() >= MAX_SAMPLE_BYTES
        {
            break;
        }
        // Sample only the version selected by the runtime's archive priority.
        if manager
            .find(&entry.entry_name)
            .is_none_or(|selected| selected.archive_path != entry.archive_path)
        {
            continue;
        }
        let Ok(size) = manager.decoded_size_by_entry(entry) else {
            continue;
        };
        if size < BCS_MAGIC.len() as u64
            || size > MAX_RESOURCE_BYTES
            || *read_bytes + size + entry.packed_size > MAX_READ_BYTES
        {
            continue;
        }
        inspected += 1;
        *read_bytes += size + entry.packed_size;
        let Ok(bytes) = manager.read_by_entry_decoded(entry) else {
            continue;
        };
        if append_scenario_text(&bytes, sample) {
            *bcs_probes += 1;
        }
    }
}

fn probe_root_loose_scripts(
    manager: &ResourceManager,
    policy: Option<&FilePolicy>,
    scenario_entry_names: &BTreeSet<String>,
    non_scenario_entry_names: &BTreeSet<String>,
    sample: &mut Vec<u8>,
    bcs_probes: &mut usize,
    read_bytes: &mut u64,
) {
    let mut names: Vec<String> = if let Some(policy) = policy {
        policy
            .enumerate("bgi-resource/*", false, 512, false)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|path| {
                let leaf = path.rsplit(['/', '\\']).next().unwrap_or(&path);
                if leaf.is_empty() || leaf.starts_with('.') {
                    None
                } else {
                    Some(leaf.to_string())
                }
            })
            .collect()
    } else {
        let root = &manager.archives().root;
        std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let meta = entry.metadata().ok()?;
                if !meta.is_file()
                    || meta.len() < BCS_MAGIC.len() as u64
                    || meta.len() > MAX_RESOURCE_BYTES
                {
                    return None;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    None
                } else {
                    Some(name)
                }
            })
            .collect()
    };

    names.retain(|name| !has_excluded_script_extension(&name.to_ascii_lowercase()));
    names.sort_by_cached_key(|name| {
        let lower = name.to_ascii_lowercase();
        let rank: u8 = if scenario_entry_names.contains(&lower) {
            0
        } else if non_scenario_entry_names.contains(&lower) {
            2
        } else {
            1
        };
        (rank, lower)
    });

    let mut inspected = 0usize;
    let root = &manager.archives().root;
    for name in names {
        if *bcs_probes >= MAX_PROBES
            || inspected >= MAX_INSPECTED
            || sample.len() >= MAX_SAMPLE_BYTES
            || *read_bytes >= MAX_READ_BYTES
        {
            break;
        }
        let bytes = if let Some(policy) = policy {
            let Some(meta) = policy.metadata(&format!("bgi-resource/{name}")) else {
                continue;
            };
            if meta.is_dir()
                || meta.len() < BCS_MAGIC.len() as u64
                || meta.len() > MAX_RESOURCE_BYTES
                || *read_bytes + meta.len() > MAX_READ_BYTES
            {
                continue;
            }
            inspected += 1;
            *read_bytes += meta.len();
            match policy.read_resource(&name, MAX_RESOURCE_BYTES) {
                Ok(bytes) => bytes,
                Err(_) => continue,
            }
        } else {
            let path = root.join(&name);
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file()
                || meta.len() < BCS_MAGIC.len() as u64
                || meta.len() > MAX_RESOURCE_BYTES
                || *read_bytes + meta.len() > MAX_READ_BYTES
            {
                continue;
            }
            inspected += 1;
            *read_bytes += meta.len();
            match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(_) => continue,
            }
        };
        if append_scenario_text(&bytes, sample) {
            *bcs_probes += 1;
        }
    }
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

/// Extract non-ASCII string literals from legacy headerless BGI scenario
/// binaries (e.g. older `PackFile` `data010.arc` scripts starting directly with
/// the `load_base; push_int <frame>; add; store_base` prologue rather than the
/// `BurikoCompiledScriptVer1.00\0` header).
fn append_headerless_scenario_text(bytes: &[u8], sample: &mut Vec<u8>) -> bool {
    if bytes.len() < 32 {
        return false;
    }
    let Some(w0) = read_u32_le(bytes, 0) else {
        return false;
    };
    let Some(w1) = read_u32_le(bytes, 4) else {
        return false;
    };
    let Some(frame_size) = read_u32_le(bytes, 8) else {
        return false;
    };
    let Some(w3) = read_u32_le(bytes, 12) else {
        return false;
    };
    let Some(w4) = read_u32_le(bytes, 16) else {
        return false;
    };
    if w0 != 0x10 || w1 != 0x00 || frame_size > 0x10000 || frame_size % 4 != 0 || w3 != 0x20 || w4 != 0x11
    {
        return false;
    }

    let limit = (sample.len() + MAX_SCRIPT_SAMPLE_BYTES).min(MAX_SAMPLE_BYTES);
    let mut seen = BTreeSet::new();
    let mut pos = 0usize;
    let mut data_start = bytes.len();
    while pos + 4 <= data_start {
        let Some(opcode) = read_u32_le(bytes, pos) else {
            break;
        };
        if opcode > 0x3ff {
            break;
        }
        pos += 4;
        match opcode {
            0x03 => {
                let Some(offset) = read_u32_le(bytes, pos) else {
                    break;
                };
                pos += 4;
                let str_offset = offset as usize;
                if str_offset < pos || str_offset >= bytes.len() {
                    continue;
                }
                data_start = data_start.min(str_offset);
                if !seen.insert(offset) {
                    continue;
                }
                let rest = &bytes[str_offset..];
                let Some(end) = rest.iter().position(|byte| *byte == 0) else {
                    continue;
                };
                let text = &rest[..end];
                if text.is_ascii() || sample.len() + text.len() + 1 > limit {
                    continue;
                }
                sample.extend_from_slice(text);
                sample.push(b'\n');
            }
            0x00 | 0x01 | 0x02 | 0x08 | 0x09 | 0x0a | 0x17 | 0x19 | 0x3f | 0x7e => {
                pos = pos.saturating_add(4);
            }
            0x7f => {
                if let Some(offset) = read_u32_le(bytes, pos) {
                    let str_offset = offset as usize;
                    if str_offset >= pos + 8 && str_offset < bytes.len() {
                        data_start = data_start.min(str_offset);
                    }
                }
                pos = pos.saturating_add(8);
            }
            0x7b => {
                pos = pos.saturating_add(12);
            }
            _ => {}
        }
    }
    !seen.is_empty()
}

fn append_scenario_text(bytes: &[u8], sample: &mut Vec<u8>) -> bool {
    if !bytes.starts_with(BCS_MAGIC) {
        return append_headerless_scenario_text(bytes, sample);
    }
    let Some(program) = ethornell_script::bcs::parse_bcs(bytes) else {
        return false;
    };
    let limit = (sample.len() + MAX_SCRIPT_SAMPLE_BYTES).min(MAX_SAMPLE_BYTES);
    let mut seen = BTreeSet::new();
    for reference in program
        .commands
        .iter()
        .flat_map(|command| &command.string_refs)
    {
        if !seen.insert(reference.offset) {
            continue;
        }
        let Some(rest) = bytes.get(reference.offset as usize..) else {
            continue;
        };
        let Some(end) = rest.iter().position(|byte| *byte == 0) else {
            continue;
        };
        let text = &rest[..end];
        if text.is_ascii() || sample.len() + text.len() + 1 > limit {
            continue;
        }
        // Read the original bytes. parse_bcs decodes its inspection strings as
        // Shift-JIS, which can already replace valid GBK with U+FFFD.
        sample.extend_from_slice(text);
        sample.push(b'\n');
    }
    true
}

fn detect_sample(sample: &[u8], sjis_tunnel: Option<&SjisTunnelTable>) -> &'static Encoding {
    // Localized BCS may be pure UTF-8 or predominantly UTF-8 dialogue mixed
    // with a handful of untranslated Shift-JIS internal/error strings.
    if is_predominantly_utf8(sample) {
        return UTF_8;
    }
    // Shift-JIS tunnel pairs use low trail bytes (0x01..=0x3F) that are invalid
    // in GBK; keep Shift-JIS so the tunnel table decodes them cleanly.
    if sjis_tunnel.is_some_and(|tunnel| tunnel.contains_tunnel_pairs(sample)) {
        return SHIFT_JIS;
    }
    if sample.iter().filter(|byte| **byte >= 0x80).count() < MIN_NON_ASCII_BYTES {
        return SHIFT_JIS;
    }
    let mut detector = EncodingDetector::new();
    detector.feed(sample, true);
    // Supported display code pages. A weak or unrelated guess retains
    // the original Japanese default.
    let guess = detector.guess(None, false);
    if guess == UTF_8 {
        UTF_8
    } else if guess == GBK {
        GBK
    } else if guess == BIG5 {
        BIG5
    } else {
        SHIFT_JIS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_bcs(strings: &[&[u8]]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(BCS_MAGIC);
        buf.extend_from_slice(&12u32.to_le_bytes()); // header_size
        buf.extend_from_slice(&0u32.to_le_bytes()); // namespace count
        buf.extend_from_slice(&0u32.to_le_bytes()); // sub count
        let body_start = 12 + 0x1c;
        assert_eq!(buf.len(), body_start);

        // Each push_string command is 8 bytes (opcode 3 + offset); final ret is 4 bytes.
        let code_len = strings.len() * 8 + 4;
        let mut string_pool = Vec::new();
        let mut offsets = Vec::with_capacity(strings.len());
        for s in strings {
            offsets.push((code_len + string_pool.len()) as u32);
            string_pool.extend_from_slice(s);
            string_pool.push(0);
        }
        for offset in offsets {
            buf.extend_from_slice(&3u32.to_le_bytes());
            buf.extend_from_slice(&offset.to_le_bytes());
        }
        buf.extend_from_slice(&0x1bu32.to_le_bytes());
        buf.extend_from_slice(&string_pool);
        buf.resize(buf.len().max(body_start + 28), 0);
        buf
    }

    fn build_arc_v2(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"BURIKO ARC20");
        out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        let mut offset = 0u32;
        for (name, data) in entries {
            let mut rec = [0u8; 128];
            rec[..name.len()].copy_from_slice(name.as_bytes());
            rec[96..100].copy_from_slice(&offset.to_le_bytes());
            rec[100..104].copy_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&rec);
            offset += data.len() as u32;
        }
        for (_, data) in entries {
            out.extend_from_slice(data);
        }
        out
    }

    #[test]
    fn game_encodings_are_explicit_and_scenario_inherits_system() {
        let read =
            |text: &str| GameEncodings::from_file(Ok(format!("[game]\n{text}").into_bytes()));
        let default = GameEncodings::from_file(Err(io::ErrorKind::NotFound.into())).unwrap();
        assert_eq!(default.system(), SHIFT_JIS);
        assert_eq!(default.scenario(), SHIFT_JIS);
        let inherited = read("system_nls = \"gbk\"").unwrap();
        assert_eq!(inherited.system(), GBK);
        assert_eq!(inherited.scenario(), GBK);
        let separate = read("system_nls = \"sjis\"\nnls = \"UTF-8\"").unwrap();
        assert_eq!(separate.system(), SHIFT_JIS);
        assert_eq!(separate.scenario(), UTF_8);
        assert!(read("nls = \"auto\"").is_err());
        assert!(read("system_nls = 932").is_err());
    }

    #[test]
    fn auto_detect_prefers_root_loose_gbk_scripts_over_sjis_base_archive() {
        let dir = std::env::temp_dir().join(format!(
            "ethornell-auto-loose-gbk-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let jp_line = SHIFT_JIS
            .encode("これは日本語のベースシナリオテキストです。テスト用の文章を十分に長くしています。")
            .0
            .into_owned();
        let jp_bcs = synthetic_bcs(&[&jp_line, &jp_line]);
        let arc = build_arc_v2(&[("001_01", &jp_bcs)]);
        std::fs::write(dir.join("data01000.arc"), &arc).unwrap();

        let cn_line = GBK
            .encode("我走出学院的教学楼，朝着校门走去，尽管这里已经是临时停课了，但还是有相当多的人聚集在校园里面。")
            .0
            .into_owned();
        let cn_bcs = synthetic_bcs(&[&cn_line, &cn_line]);
        std::fs::write(dir.join("001_01"), &cn_bcs).unwrap();

        let manager = ResourceManager::open_game_with_encoding(
            &dir,
            ethornell_archive::ResourceBudget::default(),
            SHIFT_JIS,
        )
        .unwrap();
        let resolved = select_with_policy(&manager, None, None, None);
        assert_eq!(resolved, GBK);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_detect_keeps_shift_jis_when_sjis_tunnel_table_is_present() {
        let dir = std::env::temp_dir().join(format!(
            "ethornell-auto-sjis-tunnel-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut table_bytes = Vec::new();
        for ch in ['这', '里', '门', '临', '时', '课', '还', '当', '鵺'] {
            table_bytes.extend_from_slice(&(ch as u16).to_le_bytes());
        }
        std::fs::write(dir.join("sjis_ext.bin"), &table_bytes).unwrap();
        let tunnel = SjisTunnelTable::from_utf16le_bytes(&table_bytes).unwrap();

        let jp_bcs = synthetic_bcs(&[&SHIFT_JIS.encode("日本語シナリオ").0]);
        std::fs::write(
            dir.join("data01000.arc"),
            build_arc_v2(&[("101", &jp_bcs)]),
        )
        .unwrap();

        let cn_tunnel = tunnel.encode(
            "我走出学院的教学楼，朝着校门走去，尽管这里已经是临时停课了，但还是有相当多的人。",
        );
        std::fs::write(dir.join("101"), synthetic_bcs(&[&cn_tunnel, &cn_tunnel])).unwrap();

        let manager = ResourceManager::open_game_with_encoding(
            &dir,
            ethornell_archive::ResourceBudget::default(),
            SHIFT_JIS,
        )
        .unwrap();
        let mut encodings = GameEncodings {
            system_nls: TextEncoding::ShiftJis,
            nls: Some(TextEncoding::Auto),
            sjis_tunnel: None,
        };
        encodings = encodings.resolve_auto(&manager, None);
        assert!(encodings.sjis_tunnel.is_some());
        assert!(encodings.use_cjk_font());
        assert_eq!(encodings.scenario(), SHIFT_JIS);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_detect_overlay_non_bcs_files_do_not_starve_gbk_script_probes() {
        let dir = std::env::temp_dir().join(format!(
            "ethornell-auto-overlay-non-bcs-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let game_dir = dir.join("game");
        let user_dir = dir.join("user");
        let overlay = game_dir.join(".retrom/patches/cn/files");
        std::fs::create_dir_all(&overlay).unwrap();
        std::fs::create_dir_all(&user_dir).unwrap();

        let jp_line = SHIFT_JIS
            .encode("これは日本語のベースシナリオテキストです。テスト用の文章を十分に長くしています。")
            .0
            .into_owned();
        let jp_bcs = synthetic_bcs(&[&jp_line, &jp_line]);
        std::fs::write(
            game_dir.join("data01000.arc"),
            build_arc_v2(&[("z_script_01", &jp_bcs)]),
        )
        .unwrap();

        // Populate 40 non-BCS overlay files sorting alphabetically before `z_script_01`.
        for idx in 0..40 {
            let mut fake_img = b"CompressedBG___\0".to_vec();
            fake_img.resize(128, idx as u8);
            std::fs::write(overlay.join(format!("a_cg_{idx:03}")), &fake_img).unwrap();
        }
        let cn_line = GBK
            .encode("我走出学院的教学楼，朝着校门走去，尽管这里已经是临时停课了，但还是有相当多的人聚集在校园里面。")
            .0
            .into_owned();
        std::fs::write(
            overlay.join("z_script_01"),
            synthetic_bcs(&[&cn_line, &cn_line]),
        )
        .unwrap();

        let policy = FilePolicy::new_with_overlays(
            &game_dir,
            &user_dir,
            &[".retrom/patches/cn/files".to_string()],
        )
        .unwrap();
        let manager = policy.open_manager_with_encoding(SHIFT_JIS).unwrap();
        let resolved = select_with_policy(&manager, Some(&policy), None, None);
        assert_eq!(resolved, GBK);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_detect_recognizes_big5_overlay_scripts() {
        let dir = std::env::temp_dir().join(format!(
            "ethornell-auto-overlay-big5-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let game_dir = dir.join("game");
        let user_dir = dir.join("user");
        let overlay = game_dir.join(".retrom/patches/cht/files");
        std::fs::create_dir_all(&overlay).unwrap();
        std::fs::create_dir_all(&user_dir).unwrap();

        let jp_line = SHIFT_JIS
            .encode("これは日本語のベースシナリオテキストです。テスト用の文章を十分に長くしています。")
            .0
            .into_owned();
        std::fs::write(
            game_dir.join("data01000.arc"),
            build_arc_v2(&[("001_01", &synthetic_bcs(&[&jp_line]))]),
        )
        .unwrap();

        let cht_line = BIG5
            .encode("這是一段繁體中文的測試劇情文本，用來驗證自動編碼檢測能否正確識別 Big5 編碼的補丁腳本內容。")
            .0
            .into_owned();
        std::fs::write(
            overlay.join("001_01"),
            synthetic_bcs(&[&cht_line, &cht_line]),
        )
        .unwrap();

        let policy = FilePolicy::new_with_overlays(
            &game_dir,
            &user_dir,
            &[".retrom/patches/cht/files".to_string()],
        )
        .unwrap();
        let manager = policy.open_manager_with_encoding(SHIFT_JIS).unwrap();
        let resolved = select_with_policy(&manager, Some(&policy), None, None);
        assert_eq!(resolved, BIG5);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn build_arc_v1(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"PackFile    ");
        out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        let mut offset = 0u32;
        for (name, data) in entries {
            let mut rec = [0u8; 32];
            rec[..name.len()].copy_from_slice(name.as_bytes());
            rec[16..20].copy_from_slice(&offset.to_le_bytes());
            rec[20..24].copy_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&rec);
            offset += data.len() as u32;
        }
        for (_, data) in entries {
            out.extend_from_slice(data);
        }
        out
    }

    fn synthetic_headerless_scenario(strings: &[&[u8]]) -> Vec<u8> {
        let mut buf = Vec::new();
        // Legacy headerless BGI frame-setup prologue:
        // load_base; push_int 4; add; store_base
        for word in [0x10u32, 0x00, 0x04, 0x20, 0x11] {
            buf.extend_from_slice(&word.to_le_bytes());
        }
        let code_len = buf.len() + strings.len() * 8 + 4;
        let mut pool = Vec::new();
        let mut offsets = Vec::with_capacity(strings.len());
        for s in strings {
            offsets.push((code_len + pool.len()) as u32);
            pool.extend_from_slice(s);
            pool.push(0);
        }
        for offset in offsets {
            buf.extend_from_slice(&3u32.to_le_bytes());
            buf.extend_from_slice(&offset.to_le_bytes());
        }
        buf.extend_from_slice(&0x1bu32.to_le_bytes());
        buf.extend_from_slice(&pool);
        buf
    }

    #[test]
    fn auto_detect_recognizes_utf8_overlay_scripts_with_untranslated_sjis_lines() {
        let dir = std::env::temp_dir().join(format!(
            "ethornell-auto-overlay-utf8-mixed-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let game_dir = dir.join("game");
        let user_dir = dir.join("user");
        let overlay = game_dir.join(".retrom/patches/utf8");
        std::fs::create_dir_all(&overlay).unwrap();
        std::fs::create_dir_all(&user_dir).unwrap();

        let jp_line = SHIFT_JIS
            .encode("これは日本語のベースシナリオテキストです。テスト用の文章を十分に長くしています。")
            .0
            .into_owned();
        std::fs::write(
            game_dir.join("data01000.arc"),
            build_arc_v2(&[("00com_01", &synthetic_bcs(&[&jp_line]))]),
        )
        .unwrap();

        let untranslated_sjis = SHIFT_JIS
            .encode("指定されたラベルは見つかりませんでした。")
            .0
            .into_owned();
        let utf8_line_a = "「——我喜欢你！」教室里突然响起了清脆的声音，打破了午后的宁静。".as_bytes();
        let utf8_line_b = "政治家站在演讲台上，面向台下的人群缓缓开口说道。".as_bytes();
        std::fs::write(
            overlay.join("00com_01"),
            synthetic_bcs(&[&untranslated_sjis, utf8_line_a, utf8_line_b]),
        )
        .unwrap();

        let policy = FilePolicy::new_with_overlays(
            &game_dir,
            &user_dir,
            &[".retrom/patches/utf8".to_string()],
        )
        .unwrap();
        let manager = policy.open_manager_with_encoding(SHIFT_JIS).unwrap();
        let resolved = select_with_policy(&manager, Some(&policy), None, None);
        assert_eq!(resolved, UTF_8);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_detect_recognizes_legacy_headerless_gbk_scenario_in_overlay_packfile() {
        let dir = std::env::temp_dir().join(format!(
            "ethornell-auto-overlay-headerless-gbk-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let game_dir = dir.join("game");
        let user_dir = dir.join("user");
        let overlay = game_dir.join(".retrom/patches/legacy");
        std::fs::create_dir_all(&overlay).unwrap();
        std::fs::create_dir_all(&user_dir).unwrap();

        let jp_line = SHIFT_JIS
            .encode("これは旧形式の日本語シナリオデータです。テスト用に十分な長さを持たせています。")
            .0
            .into_owned();
        std::fs::write(
            game_dir.join("data010.arc"),
            build_arc_v1(&[("Scenario0002", &synthetic_headerless_scenario(&[&jp_line]))]),
        )
        .unwrap();

        let cn_line_a = GBK
            .encode("　──那个时候，我只能带着这样的心情仰望夜空。")
            .0
            .into_owned();
        let cn_line_b = GBK
            .encode("　在这座城市之上所能看到的天空，就算退一万步也无法称其为美丽。")
            .0
            .into_owned();
        std::fs::write(
            overlay.join("data010.arc"),
            build_arc_v1(&[(
                "Scenario0002",
                &synthetic_headerless_scenario(&[&cn_line_a, &cn_line_b]),
            )]),
        )
        .unwrap();

        let policy = FilePolicy::new_with_overlays(
            &game_dir,
            &user_dir,
            &[".retrom/patches/legacy".to_string()],
        )
        .unwrap();
        let manager = policy.open_manager_with_encoding(SHIFT_JIS).unwrap();
        let resolved = select_with_policy(&manager, Some(&policy), None, None);
        assert_eq!(resolved, GBK);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
