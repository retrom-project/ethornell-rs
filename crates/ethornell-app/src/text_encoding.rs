//! Explicit game code pages shared by desktop and hosted runtimes.

use chardetng::EncodingDetector;
use encoding_rs::{Encoding, GBK, SHIFT_JIS, UTF_8};
use ethornell_archive::ResourceManager;
use ethornell_core::{EthornellError, Result};
use std::{collections::BTreeSet, io, path::Path};

const CONFIG_FILE: &str = "config.toml";
const MAX_PROBES: usize = 24;
const MAX_RESOURCE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_READ_BYTES: u64 = 12 * 1024 * 1024;
const MAX_SCRIPT_SAMPLE_BYTES: usize = 2048;
const MAX_SAMPLE_BYTES: usize = 16 * 1024;
const MIN_NON_ASCII_BYTES: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextEncoding {
    #[default]
    ShiftJis,
    Gbk,
    Utf8,
    Auto,
}

impl std::str::FromStr for TextEncoding {
    type Err = String;

    fn from_str(label: &str) -> std::result::Result<Self, Self::Err> {
        match label.trim().to_ascii_lowercase().as_str() {
            "shift_jis" | "shift-jis" | "sjis" | "cp932" => Ok(Self::ShiftJis),
            "gbk" | "cp936" | "windows-936" => Ok(Self::Gbk),
            "utf8" | "utf-8" => Ok(Self::Utf8),
            "auto" => Ok(Self::Auto),
            _ => Err(format!(
                "unsupported text encoding {label:?}; use sjis, gbk, utf8 or auto"
            )),
        }
    }
}

impl TextEncoding {
    fn resolve_explicit(self) -> &'static Encoding {
        match self {
            Self::ShiftJis | Self::Auto => SHIFT_JIS,
            Self::Gbk => GBK,
            Self::Utf8 => UTF_8,
        }
    }

    pub(crate) fn resolve(self, manager: &ResourceManager) -> &'static Encoding {
        match self {
            Self::Auto => select(manager, None),
            other => other.resolve_explicit(),
        }
    }

    pub(crate) fn from_encoding(encoding: &'static Encoding) -> Self {
        if encoding == GBK {
            Self::Gbk
        } else if encoding == UTF_8 {
            Self::Utf8
        } else {
            Self::ShiftJis
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct GameEncodings {
    pub system_nls: TextEncoding,
    pub nls: Option<TextEncoding>,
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

    pub(crate) fn system(self) -> &'static Encoding {
        self.system_nls.resolve_explicit()
    }

    pub(crate) fn scenario(self) -> &'static Encoding {
        self.nls.unwrap_or(self.system_nls).resolve_explicit()
    }

    pub(crate) fn resolve_auto(mut self, manager: &ResourceManager) -> Self {
        if self.nls == Some(TextEncoding::Auto) {
            self.nls = Some(TextEncoding::from_encoding(select(manager, None)));
        }
        self
    }

    pub(crate) fn open_game(self, root: &Path) -> Result<ethornell_archive::ResourceManager> {
        ethornell_archive::ResourceManager::open_game_with_encoding(
            root,
            ethornell_archive::ResourceBudget::default(),
            self.system(),
        )
    }

    pub(crate) fn use_cjk_font(self) -> bool {
        self.system() != SHIFT_JIS || self.scenario() != SHIFT_JIS
    }

    pub(crate) fn configure_vm(self, vm: &mut ethornell_vm::Vm) {
        vm.set_game_encodings(self.system(), self.scenario());
        vm.set_graph_text_encoding(self.scenario());
    }
}

pub(crate) fn select(manager: &ResourceManager, label: Option<&str>) -> &'static Encoding {
    if let Some(label) = label {
        let encoding = match label.trim().to_ascii_lowercase().as_str() {
            "gbk" | "cp936" | "windows-936" => Some(GBK),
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
    let mut sample = Vec::new();
    let mut probes = 0;
    let mut read_bytes = 0;
    let mut candidates = manager.list();
    let scenario_entry_names: BTreeSet<String> = candidates
        .iter()
        .filter(|entry| {
            let archive = entry
                .archive_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase();
            archive.starts_with("data01")
                || archive.contains("script")
                || archive.contains("scenario")
        })
        .map(|entry| entry.entry_name.to_ascii_lowercase())
        .collect();
    // Scenario archives normally use data01xxx.arc. Other archive names are
    // supported, but images and sound must not consume the probe budget first.
    candidates.retain(|entry| {
        let name = entry.entry_name.to_ascii_lowercase();
        let archive = entry
            .archive_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        !name.ends_with("._bp")
            && !name.ends_with(".gdb")
            && !name.ends_with(".hvl")
            && !name.ends_with(".ogg")
            && !name.ends_with(".wav")
            && !name.ends_with(".mp3")
            && !name.ends_with(".mpg")
            && !name.ends_with(".mpeg")
            && !name.ends_with(".wmv")
            && !name.ends_with(".png")
            && !name.ends_with(".jpg")
            && !name.ends_with(".bmp")
            && !name.ends_with(".ttf")
            && !name.ends_with(".otf")
            && !name.ends_with(".dll")
            && !name.ends_with(".exe")
            && !archive.eq_ignore_ascii_case("sysgrp.arc")
            && !archive.eq_ignore_ascii_case("sysprg.arc")
            && !archive.eq_ignore_ascii_case("system.arc")
            && entry.packed_size <= MAX_RESOURCE_BYTES
    });
    candidates.sort_by_cached_key(|entry| {
        let is_overlay = manager.is_overlay_entry(entry);
        let archive = entry
            .archive_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        let entry_lower = entry.entry_name.to_ascii_lowercase();
        let scenario = archive.starts_with("data01")
            || archive.contains("script")
            || archive.contains("scenario")
            || (is_overlay
                && manager.is_loose_overlay_entry(entry)
                && scenario_entry_names.contains(&entry_lower));
        (!is_overlay, !scenario, archive, entry_lower)
    });
    for entry in candidates {
        if probes >= MAX_PROBES || sample.len() >= MAX_SAMPLE_BYTES {
            break;
        }
        // Sample only the version selected by the runtime's archive priority.
        if manager
            .find(&entry.entry_name)
            .is_none_or(|selected| selected.archive_path != entry.archive_path)
        {
            continue;
        }
        probes += 1;
        let Ok(size) = manager.decoded_size_by_entry(&entry) else {
            continue;
        };
        if size > MAX_RESOURCE_BYTES || read_bytes + size + entry.packed_size > MAX_READ_BYTES {
            continue;
        }
        read_bytes += size + entry.packed_size;
        let Ok(bytes) = manager.read_by_entry_decoded(&entry) else {
            continue;
        };
        append_scenario_text(&bytes, &mut sample);
    }
    let encoding = detect_sample(&sample);
    tracing::info!(
        encoding = encoding.name(),
        source = "auto",
        sample_bytes = sample.len(),
        probes,
        "game display text encoding configured"
    );
    encoding
}

fn append_scenario_text(bytes: &[u8], sample: &mut Vec<u8>) {
    let Some(program) = ethornell_script::bcs::parse_bcs(bytes) else {
        return;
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
}

fn detect_sample(sample: &[u8]) -> &'static Encoding {
    // Localized BCS may be mostly ASCII with only a few UTF-8 quotation
    // marks. Do not require the legacy detector's 64 non-ASCII byte minimum
    // before recognizing an otherwise fully valid Unicode sample.
    if !sample.is_ascii() && std::str::from_utf8(sample).is_ok() {
        return UTF_8;
    }
    if sample.iter().filter(|byte| **byte >= 0x80).count() < MIN_NON_ASCII_BYTES {
        return SHIFT_JIS;
    }
    let mut detector = EncodingDetector::new();
    detector.feed(sample, true);
    // These are the two supported legacy display code pages. A weak or
    // unrelated guess retains the original Japanese default.
    if detector.guess(None, false) == GBK {
        GBK
    } else {
        SHIFT_JIS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
