use ab_glyph::{Font, FontArc, FontVec, PxScale, ScaleFont, VariableFont};
use ethornell_core::{EthornellError, Result};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// High-frequency 20-character Simplified Chinese core coverage probe.
/// Every character in this set MUST exist in `cmap` for a font to be accepted
/// as a primary Simplified Chinese font under `font_priority`.
pub const SC_CORE_COVERAGE_PROBE: &[char] = &[
    '这', '们', '说', '没', '对', '让', '还', '进',
    '给', '过', '会', '来', '着', '里', '么', '为',
    '种', '样', '点', '头',
];

/// Rare 4-character Simplified Chinese extended coverage probe used for
/// graded scoring/ranking rather than an all-or-nothing cliff, because
/// `FontFallback` supplies per-glyph fallback from the system/base CJK font.
pub const SC_EXTENDED_COVERAGE_PROBE: &[char] = &['鲷', '邋', '遢', '骤'];

/// Canonical 24-character Simplified Chinese coverage probe (`SC_CORE_COVERAGE_PROBE`
/// + `SC_EXTENDED_COVERAGE_PROBE`), retained for backward compatibility.
pub const SC_COVERAGE_PROBE: &[char] = &[
    '这', '们', '说', '没', '对', '让', '还', '进',
    '给', '过', '会', '来', '着', '里', '么', '为',
    '种', '样', '点', '头', '鲷', '邋', '遢', '骤',
];

/// OpenType CJK region classification derived from the `name` table and
/// `OS/2` `ulCodePageRange1` bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CjkFontRegion {
    /// Explicitly declares Simplified Chinese (`name` SC tag or `OS/2` CP936 bit 18).
    SimplifiedChinese,
    /// Explicitly declares a non-SC CJK region (JP/KR/TC/HK) without SC.
    NonScCjk,
    /// No CJK region declared in `name` or `OS/2` codepage bits (e.g., synthetic/neutral TTF).
    Neutral,
}

/// Graded Simplified Chinese suitability assessment for a single font face.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScFontAssessment {
    pub core_covered: usize,
    pub core_total: usize,
    pub extended_covered: usize,
    pub extended_total: usize,
    pub region: CjkFontRegion,
}

impl ScFontAssessment {
    /// Whether this face is acceptable as a primary Simplified Chinese font
    /// under `font_priority`: requires 100% of [`SC_CORE_COVERAGE_PROBE`]
    /// (20/20) and rejects faces explicitly tagged as non-SC CJK (JP/KR/TC/HK).
    pub fn is_acceptable_sc(&self) -> bool {
        self.core_covered == self.core_total && self.region != CjkFontRegion::NonScCjk
    }

    /// Deterministic ranking tuple for comparing SC candidates (higher wins):
    /// SC-region + full extended > SC-region + partial extended >
    /// neutral + full extended > neutral + partial extended.
    pub fn sc_rank(&self) -> Option<(u8, usize)> {
        if !self.is_acceptable_sc() {
            return None;
        }
        let region_tier = match self.region {
            CjkFontRegion::SimplifiedChinese => 2,
            CjkFontRegion::Neutral => 1,
            CjkFontRegion::NonScCjk => return None,
        };
        Some((region_tier, self.extended_covered))
    }
}

const OS2_CP_JIS_JP: u32 = 1 << 17;
const OS2_CP_SC: u32 = 1 << 18;
const OS2_CP_KR: u32 = 1 << 19;
const OS2_CP_TC: u32 = 1 << 20;

fn classify_name_table_region(name_bytes: &[u8]) -> (bool, bool) {
    let Some(table) = ttf_parser::name::Table::parse(name_bytes) else {
        return (false, false);
    };
    let mut has_sc = false;
    let mut has_non_sc = false;
    for record in table.names {
        if !matches!(
            record.name_id,
            ttf_parser::name_id::FAMILY
                | ttf_parser::name_id::SUBFAMILY
                | ttf_parser::name_id::FULL_NAME
                | ttf_parser::name_id::POST_SCRIPT_NAME
                | ttf_parser::name_id::TYPOGRAPHIC_FAMILY
        ) {
            continue;
        }
        let Some(raw) = record.to_string() else {
            continue;
        };
        let (sc, non_sc) = classify_font_name_markers(&raw);
        has_sc |= sc;
        has_non_sc |= non_sc;
    }
    (has_sc, has_non_sc)
}

fn classify_font_name_markers(raw: &str) -> (bool, bool) {
    let lower = raw.trim().to_lowercase();
    if lower.is_empty() {
        return (false, false);
    }
    let spaced: String = lower
        .chars()
        .map(|ch| if matches!(ch, '-' | '_' | '.' | '/') { ' ' } else { ch })
        .collect();

    const SC_PHRASES: &[&str] = &[
        "cjk sc",
        "cjksc",
        "sans sc",
        "serif sc",
        "mono sc",
        "source han sans sc",
        "source han serif sc",
        "source han sans cn",
        "source han serif cn",
        "notosanssc",
        "notoserifsc",
        "notosanscjksc",
        "notoserifcjksc",
        "sourcehansanssc",
        "sourcehanserifsc",
        "sourcehansanscn",
        "sourcehanserifcn",
        "hans",
        "simsun",
        "nsimsun",
        "simhei",
        "fangsong",
        "kaiti",
        "microsoft yahei",
        "yahei",
        "pingfang sc",
        "pingfangsc",
        "heiti sc",
        "songti sc",
        "kaiti sc",
        "siyuan",
        "wenquanyi",
        "wqy",
        "gb2312",
        "gb18030",
        "gbk",
        "zh cn",
        "zh hans",
        "简体",
        "简中",
        "思源黑体 cn",
        "思源宋体 cn",
        "微软雅黑",
        "黑体",
        "宋体",
        "楷体",
        "仿宋",
        "华文",
        "方正",
        "霞鹜",
    ];
    const NON_SC_PHRASES: &[&str] = &[
        "cjk jp",
        "cjkjp",
        "sans jp",
        "serif jp",
        "mono jp",
        "source han sans jp",
        "source han serif jp",
        "source han sans j",
        "source han serif j",
        "notosansjp",
        "notoserifjp",
        "notosanscjkjp",
        "notoserifcjkjp",
        "sourcehansansjp",
        "sourcehanserifjp",
        "ms gothic",
        "ms pgothic",
        "ms ui gothic",
        "ms mincho",
        "ms pmincho",
        "msgothic",
        "msmincho",
        "yu gothic",
        "yugothic",
        "yu mincho",
        "yumincho",
        "meiryo",
        "hiragino",
        "ipaex",
        "ipagothic",
        "ipamincho",
        "ipapgothic",
        "ipapmincho",
        "vl gothic",
        "vlgothic",
        "takao",
        "mplus",
        "kozuka",
        "biz udgothic",
        "biz udmincho",
        "hggothic",
        "hgmincho",
        "hgsgothic",
        "hgsmincho",
        "motoya",
        "genjyuu",
        "genshin",
        "ja jp",
        "ｍｓ ゴシック",
        "ｍｓ 明朝",
        "游ゴシック",
        "游明朝",
        "メイリオ",
        "ヒラギノ",
        "小塚",
        "源ノ角ゴシック",
        "源ノ明朝",
        "cjk kr",
        "cjkkr",
        "sans kr",
        "serif kr",
        "mono kr",
        "source han sans kr",
        "source han serif kr",
        "source han sans k",
        "source han serif k",
        "notosanskr",
        "notoserifkr",
        "notosanscjkkr",
        "notoserifcjkkr",
        "sourcehansanskr",
        "sourcehanserifkr",
        "malgun",
        "gulim",
        "dotum",
        "batang",
        "gungsuh",
        "nanum",
        "apple sd gothic",
        "pretendard",
        "spoqa",
        "ko kr",
        "cjk tc",
        "cjktc",
        "cjk hk",
        "cjkhk",
        "sans tc",
        "serif tc",
        "mono tc",
        "sans hk",
        "serif hk",
        "mono hk",
        "source han sans tc",
        "source han sans tw",
        "source han sans hk",
        "source han serif tc",
        "source han serif tw",
        "source han serif hk",
        "notosanstc",
        "notoseriftc",
        "notosanshk",
        "notoserifhk",
        "notosanscjktc",
        "notosanscjkhk",
        "notoserifcjktc",
        "notoserifcjkhk",
        "sourcehansanstc",
        "sourcehansanshk",
        "hant",
        "mingliu",
        "pmingliu",
        "microsoft jhenghei",
        "jhenghei",
        "dfkai",
        "biaukai",
        "pingfang tc",
        "pingfang hk",
        "pingfangtc",
        "pingfanghk",
        "heiti tc",
        "songti tc",
        "zh tw",
        "zh hk",
        "zh hant",
        "繁體",
        "正黑體",
        "新細明體",
        "細明體",
        "標楷體",
    ];

    let mut has_sc = SC_PHRASES
        .iter()
        .any(|p| spaced.contains(p) || lower.contains(p));
    let mut has_non_sc = NON_SC_PHRASES
        .iter()
        .any(|p| spaced.contains(p) || lower.contains(p));

    for token in spaced.split(|ch: char| !ch.is_ascii_alphanumeric()) {
        if token.is_empty() {
            continue;
        }
        match token {
            "sc" | "cn" | "chs" | "gb" | "gbk" | "gb2312" | "gb18030" => has_sc = true,
            "jp" | "jpn" | "ja" | "kr" | "kor" | "ko" | "tc" | "tw" | "hk" | "cht" | "big5"
            | "jis" | "sjis" | "cp932" | "cp949" | "cp950" => has_non_sc = true,
            _ => {}
        }
    }
    (has_sc, has_non_sc)
}

fn classify_os2_codepage_region(os2_bytes: &[u8]) -> (bool, bool) {
    if os2_bytes.len() < 82 {
        return (false, false);
    }
    let version = u16::from_be_bytes([os2_bytes[0], os2_bytes[1]]);
    if version < 1 {
        return (false, false);
    }
    let cp1 = u32::from_be_bytes([os2_bytes[78], os2_bytes[79], os2_bytes[80], os2_bytes[81]]);
    let has_sc = (cp1 & OS2_CP_SC) != 0;
    let has_non_sc = (cp1 & (OS2_CP_JIS_JP | OS2_CP_KR | OS2_CP_TC)) != 0;
    (has_sc, has_non_sc)
}

fn classify_cjk_region(os2_bytes: Option<&[u8]>, name_bytes: Option<&[u8]>) -> CjkFontRegion {
    let (name_sc, name_non_sc) = name_bytes
        .map(classify_name_table_region)
        .unwrap_or((false, false));
    if name_sc && !name_non_sc {
        return CjkFontRegion::SimplifiedChinese;
    }
    if name_non_sc && !name_sc {
        return CjkFontRegion::NonScCjk;
    }
    let (os2_sc, os2_non_sc) = os2_bytes
        .map(classify_os2_codepage_region)
        .unwrap_or((false, false));
    if os2_sc {
        CjkFontRegion::SimplifiedChinese
    } else if os2_non_sc {
        CjkFontRegion::NonScCjk
    } else {
        CjkFontRegion::Neutral
    }
}

/// Returns the number of faces in raw TTF/OTF/TTC/OTC `bytes` (clamped to
/// `MAX_COLLECTION_FACES` for collections, `1` for a valid single-face font,
/// `0` if invalid).
pub fn font_face_count(bytes: &[u8]) -> u32 {
    if let Some(count) = ttf_parser::fonts_in_collection(bytes) {
        return count.min(MAX_COLLECTION_FACES);
    }
    u32::from(ttf_parser::Face::parse(bytes, 0).is_ok())
}

/// Inspects `face_index` inside raw TTF/OTF/TTC/OTC `bytes` and returns its
/// graded Simplified Chinese suitability assessment (core/extended `cmap`
/// coverage + OpenType `OS/2`/`name` region classification).
pub fn assess_sc_font_bytes(bytes: &[u8], face_index: u32) -> Option<ScFontAssessment> {
    let face = ttf_parser::Face::parse(bytes, face_index).ok()?;
    let core_covered = SC_CORE_COVERAGE_PROBE
        .iter()
        .filter(|&&ch| face.glyph_index(ch).is_some_and(|id| id.0 != 0))
        .count();
    let extended_covered = SC_EXTENDED_COVERAGE_PROBE
        .iter()
        .filter(|&&ch| face.glyph_index(ch).is_some_and(|id| id.0 != 0))
        .count();
    let raw = face.raw_face();
    let os2 = raw.table(ttf_parser::Tag::from_bytes(b"OS/2"));
    let name = raw.table(ttf_parser::Tag::from_bytes(b"name"));
    let region = classify_cjk_region(os2, name);
    Some(ScFontAssessment {
        core_covered,
        core_total: SC_CORE_COVERAGE_PROBE.len(),
        extended_covered,
        extended_total: SC_EXTENDED_COVERAGE_PROBE.len(),
        region,
    })
}

fn match_collection_face_index(font: &impl Font, bytes: &[u8]) -> u32 {
    let Some(count) = ttf_parser::fonts_in_collection(bytes).filter(|&count| count > 1) else {
        return 0;
    };
    const FINGERPRINT_CHARS: &[char] = &[
        'A', '0', 'あ', '한', '骨', '直', '刃', '海', '复', '這', '门', '門',
        '这', '们', '说', '没', '对', '让', '还', '进', '鲷', '邋', '遢', '骤',
    ];
    let font_glyphs = font.glyph_count();
    let font_upem = font.units_per_em();
    let font_ascent = font.ascent_unscaled();
    let font_descent = font.descent_unscaled();
    let mut best_match: Option<(usize, u32)> = None;
    for index in 0..count.min(MAX_COLLECTION_FACES) {
        let Ok(face) = ttf_parser::Face::parse(bytes, index) else {
            continue;
        };
        if usize::from(face.number_of_glyphs()) != font_glyphs {
            continue;
        }
        if font_upem.is_some_and(|u| (f32::from(face.units_per_em()) - u).abs() > 0.5) {
            continue;
        }
        if (f32::from(face.ascender()) - font_ascent).abs() > 0.5
            || (f32::from(face.descender()) - font_descent).abs() > 0.5
        {
            continue;
        }
        let mut all_match = true;
        let mut score = 0usize;
        for &ch in FINGERPRINT_CHARS {
            let expected = font.glyph_id(ch);
            let actual = face.glyph_index(ch).map_or(0, |id| id.0);
            if expected.0 != actual {
                all_match = false;
                break;
            }
            if expected.0 != 0 {
                let expected_adv = font.h_advance_unscaled(expected);
                let actual_adv = face
                    .glyph_hor_advance(ttf_parser::GlyphId(actual))
                    .map(f32::from);
                if let Some(actual_adv) = actual_adv {
                    if (actual_adv - expected_adv).abs() > 0.5 {
                        all_match = false;
                        break;
                    }
                    score += 1;
                }
            }
        }
        if all_match {
            if best_match.is_none_or(|(best_score, _)| score > best_score) {
                best_match = Some((score, index));
            }
        }
    }
    best_match.map_or(0, |(_, index)| index)
}

/// Evaluates an already-loaded [`Font`] (standalone TTF/OTF or collection TTC/OTC
/// face) using the graded Simplified Chinese probe + OpenType region classifier.
pub fn assess_sc_font(font: &impl Font) -> ScFontAssessment {
    let bytes = font.font_data();
    let face_index = match_collection_face_index(font, bytes);
    if let Some(assessment) = assess_sc_font_bytes(bytes, face_index) {
        return assessment;
    }
    let core_covered = SC_CORE_COVERAGE_PROBE
        .iter()
        .filter(|&&ch| font.glyph_id(ch).0 != 0)
        .count();
    let extended_covered = SC_EXTENDED_COVERAGE_PROBE
        .iter()
        .filter(|&&ch| font.glyph_id(ch).0 != 0)
        .count();
    ScFontAssessment {
        core_covered,
        core_total: SC_CORE_COVERAGE_PROBE.len(),
        extended_covered,
        extended_total: SC_EXTENDED_COVERAGE_PROBE.len(),
        region: CjkFontRegion::Neutral,
    }
}

/// Returns `true` when `font` passes the graded Simplified Chinese core probe
/// (20/20 [`SC_CORE_COVERAGE_PROBE`]) and is not explicitly tagged as a non-SC
/// CJK region (JP/KR/TC/HK).
pub fn font_supports_sc(font: &impl Font) -> bool {
    assess_sc_font(font).is_acceptable_sc()
}

/// How deep to descend into font directories. Distro layouts nest one or two
/// levels (`truetype/noto`, `opentype/noto`), vendor bundles rarely more.
const FONT_SCAN_DEPTH: usize = 4;
/// Directory entries the scan may visit, fonts or not, so a pathological
/// font tree cannot stall bootstrap.
const FONT_SCAN_ENTRY_LIMIT: usize = 16384;
/// Discovered files tried at most when no face matches.
const FONT_SCAN_FILE_LIMIT: usize = 4096;
/// Faces checked per TrueType/OpenType collection.
const MAX_COLLECTION_FACES: u32 = 32;

/// Stateless font loading shared by GPU text, CPU snapshots and text metrics.
/// Keep the returned FontArc in the session, not a process-wide OnceLock.
pub struct FontProvider;

impl FontProvider {
    /// BGI's logical font size measures a full-width em, not the substitute
    /// face's ascent+descent. PxScale measures the latter: using the script
    /// size directly shrinks Noto CJK (1448 height units per 1000-unit em).
    /// Keep this conversion shared by rasterization and advance measurement.
    pub fn pixel_em_scale(font: &FontArc, size: f32) -> PxScale {
        let size = size.max(1.0);
        let height = font.height_unscaled();
        let factor = font
            .units_per_em()
            .filter(|em| em.is_finite() && *em > 0.0 && height.is_finite() && height > 0.0)
            .map_or(1.0, |em| height / em);
        PxScale::from(size * factor)
    }

    /// Align replacement outlines to BGI's logical cell rather than the face's
    /// extra vertical headroom. The em-font path in sub_42DF40 subtracts
    /// max(tmAscent - 7 * height / 8, 0) from the rasterized glyph origin.
    /// Apply that same baseline limit before drawing into fixed-height cells.
    pub fn cell_ascent(font: &FontArc, size: f32) -> f32 {
        let size = size.max(1.0);
        font.as_scaled(Self::pixel_em_scale(font, size))
            .ascent()
            .min(size * 7.0 / 8.0)
    }

    /// Loads exactly the requested face (TTC/OTC indices are zero-based).
    /// Explicit selection never silently falls back to a different file/face.
    pub fn load_file(path: impl AsRef<Path>, face_index: u32) -> Result<FontArc> {
        let bytes = std::fs::read(path)?;
        Self::load_bytes(bytes, face_index)
    }

    pub fn load_bytes(bytes: Vec<u8>, face_index: u32) -> Result<FontArc> {
        let mut font = FontVec::try_from_vec_and_index(bytes, face_index).map_err(|_| {
            EthornellError::Other(format!("invalid font or face index {face_index}"))
        })?;
        // Variable fallback/game fonts can default to their thinnest face;
        // pin regular weight. Static fonts ignore the absent axis.
        let _ = font.set_variation(b"wght", 400.0);
        Ok(FontArc::new(font))
    }

    /// Loads `bytes`, selecting the highest-ranked Simplified Chinese face
    /// according to [`assess_sc_font_bytes`] when `bytes` is a multi-face
    /// TTC/OTC (falling back to face 0 when no face is SC-acceptable), and
    /// returning the loaded font together with its face index and assessment.
    pub fn load_bytes_preferring_sc_assessed(
        bytes: Vec<u8>,
    ) -> Result<(FontArc, u32, ScFontAssessment)> {
        let count = ttf_parser::fonts_in_collection(&bytes)
            .filter(|&count| count > 1)
            .map(|count| count.min(MAX_COLLECTION_FACES))
            .unwrap_or(1);
        let mut best: Option<((u8, usize), u32, ScFontAssessment)> = None;
        let mut fallback_zero: Option<ScFontAssessment> = None;
        for index in 0..count {
            let Some(assessment) = assess_sc_font_bytes(&bytes, index) else {
                continue;
            };
            if index == 0 {
                fallback_zero = Some(assessment);
            }
            if let Some(rank) = assessment.sc_rank()
                && best.is_none_or(|(best_rank, _, _)| rank > best_rank)
            {
                best = Some((rank, index, assessment));
                if rank == (2, SC_EXTENDED_COVERAGE_PROBE.len()) {
                    break;
                }
            }
        }
        let (face_index, assessment) = match best {
            Some((_, index, assessment)) => (index, assessment),
            None => (
                0,
                fallback_zero.unwrap_or(ScFontAssessment {
                    core_covered: 0,
                    core_total: SC_CORE_COVERAGE_PROBE.len(),
                    extended_covered: 0,
                    extended_total: SC_EXTENDED_COVERAGE_PROBE.len(),
                    region: CjkFontRegion::Neutral,
                }),
            ),
        };
        let font = Self::load_bytes(bytes, face_index)?;
        Ok((font, face_index, assessment))
    }

    /// Loads `bytes`, selecting the highest-ranked Simplified Chinese face
    /// when `bytes` is a multi-face TTC/OTC, or face 0 otherwise.
    pub fn load_bytes_preferring_sc(bytes: Vec<u8>) -> Result<FontArc> {
        Self::load_bytes_preferring_sc_assessed(bytes).map(|(font, _, _)| font)
    }

    /// Unique missing printable codepoints, in deterministic order. This is a
    /// cmap check, not a guarantee of shaping or of coverage of an entire script.
    pub fn missing_glyphs(font: &FontArc, text: &str) -> Vec<char> {
        required_chars(text)
            .into_iter()
            .filter(|ch| font.glyph_id(*ch).0 == 0)
            .collect()
    }

    pub fn require_coverage(font: &FontArc, text: &str) -> Result<()> {
        let missing = Self::missing_glyphs(font, text);
        if missing.is_empty() {
            Ok(())
        } else {
            Err(EthornellError::Other(format!(
                "font missing {} required glyphs: {:?}",
                missing.len(),
                missing
            )))
        }
    }

    pub fn load_system_cjk_font() -> Result<FontArc> {
        Self::load_system_for_text("A日本語中文")
    }

    /// Loads the highest-ranked Simplified Chinese system font using the graded
    /// SC probe and OpenType region assessment (avoiding JP/KR/TC collection
    /// faces such as face 0 of `NotoSansCJK.ttc`).
    pub fn load_system_sc_font() -> Result<FontArc> {
        let mut candidates: Vec<PathBuf> = super::SYSTEM_CJK_FONT_CANDIDATES
            .iter()
            .filter_map(|path| std::fs::canonicalize(path).ok())
            .collect();
        let mut files_checked = 0usize;
        let mut faces_checked = 0usize;
        let mut best: Option<((u8, usize), PathBuf, u32)> = None;
        let max_rank = (2u8, SC_EXTENDED_COVERAGE_PROBE.len());

        let mut scan_paths = |paths: &[PathBuf]| -> bool {
            for path in paths {
                files_checked += 1;
                if let Some((face, assessment)) = best_sc_face(path, &mut faces_checked)
                    && let Some(rank) = assessment.sc_rank()
                    && best.as_ref().is_none_or(|(best_rank, _, _)| rank > *best_rank)
                {
                    best = Some((rank, path.clone(), face));
                    if rank == max_rank {
                        return true;
                    }
                }
            }
            false
        };

        if !scan_paths(&candidates) {
            let mut discovered = discovered_font_files(&system_font_roots());
            discovered.retain(|path| !candidates.contains(path));
            candidates.clear();
            let _ = scan_paths(&discovered);
        }

        if let Some((_, path, face)) = best {
            let bytes = std::fs::read(&path)?;
            if assess_sc_font_bytes(&bytes, face).is_some_and(|a| a.is_acceptable_sc()) {
                let font = Self::load_bytes(bytes, face)?;
                tracing::debug!(path = %path.display(), face, "loaded system SC font");
                return Ok(font);
            }
        }
        Err(EthornellError::Other(format!(
            "no usable system Simplified Chinese font (tried {faces_checked} faces in {files_checked} files; set ETHORNELL_FONT to an SC-capable font file)"
        )))
    }

    /// Hosts should pass their own required SJIS/GBK repertoire/sample here,
    /// or validate their explicit font with require_coverage before bootstrap.
    pub fn load_system_for_text(required_text: &str) -> Result<FontArc> {
        Self::load_system_for_text_preferring(&[], required_text)
    }

    /// Like [`Self::load_system_for_text`], but first takes an installed face
    /// whose family name is one of `families`, as GDI's CreateFont resolves
    /// the face a game names. Family names (name ID 1) match in any language
    /// the face records, without case, as GDI matches `lfFaceName`. A named
    /// face that lacks `required_text` is passed over.
    pub fn load_system_for_text_preferring(
        families: &[&str],
        required_text: &str,
    ) -> Result<FontArc> {
        let mut search = SystemFontSearch::new(required_text);
        for family in families {
            if let Some(font) = search.first_match(Some(&family.trim().to_lowercase())) {
                tracing::info!(family, "loaded the requested font face from the system");
                return Ok(font);
            }
            tracing::info!(
                family,
                "requested font face is not installed; using a substitute"
            );
        }
        search.first_match(None).ok_or_else(|| {
            EthornellError::Other(format!(
                "no usable system font with required glyph coverage (tried {} faces in {} files; set ETHORNELL_FONT to a CJK-capable font file)",
                search.faces, search.files
            ))
        })
    }
}

/// The printable chars of `text`, each once, in order.
fn required_chars(text: &str) -> Vec<char> {
    text.chars()
        .filter(|ch| !ch.is_control())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Tries system font files for the first face covering the required text,
/// and counts what the last search read for the failure message.
struct SystemFontSearch {
    chars: Vec<char>,
    candidates: Vec<PathBuf>,
    /// Font files under the system roots, minus the candidates; walked only
    /// when a search misses every candidate.
    discovered: Option<Vec<PathBuf>>,
    files: usize,
    faces: usize,
}

impl SystemFontSearch {
    fn new(required: &str) -> Self {
        Self {
            chars: required_chars(required),
            candidates: super::SYSTEM_CJK_FONT_CANDIDATES
                .iter()
                .filter_map(|path| std::fs::canonicalize(path).ok())
                .collect(),
            discovered: None,
            files: 0,
            faces: 0,
        }
    }

    /// The well-known paths usually hold a match, so the font directories
    /// are walked only when none of them does. A TTC can contain regional
    /// faces, so every face of each file is checked rather than assuming
    /// face 0 supports the session's language. Only the winning file is read
    /// whole and parsed. `family` is lowercased.
    fn first_match(&mut self, family: Option<&str>) -> Option<FontArc> {
        let Self {
            chars,
            candidates,
            discovered,
            files,
            faces,
        } = self;
        (*files, *faces) = (0, 0);
        let mut check = |path: &PathBuf| {
            *files += 1;
            let face = covering_face(path, family, chars, faces)?;
            let font = FontProvider::load_file(path, face).ok()?;
            // Confirm on the parsed face, so a disagreement with the cmap
            // check can never pick a font that lacks a glyph.
            chars.iter().all(|&ch| font.glyph_id(ch).0 != 0).then(|| {
                tracing::debug!(path = %path.display(), face, "loaded system CJK font");
                font
            })
        };
        candidates.iter().find_map(&mut check).or_else(|| {
            discovered
                .get_or_insert_with(|| {
                    let mut files = discovered_font_files(&system_font_roots());
                    files.retain(|path| !candidates.contains(path));
                    files
                })
                .iter()
                .find_map(&mut check)
        })
    }
}

/// Font files discovered under `roots`, in path order. Fontconfig installs
/// are not required to place CJK fonts at the paths of
/// `SYSTEM_CJK_FONT_CANDIDATES`, so desktop hosts need this fallback
/// (`/usr/share/fonts/droid/...`, Nix profiles, etc.). Checking a file reads
/// only its `cmap`, so no name heuristic is needed to try CJK fonts first.
fn discovered_font_files(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = BTreeSet::new();
    let mut budget = FONT_SCAN_ENTRY_LIMIT;
    for root in roots {
        collect_font_files(root, FONT_SCAN_DEPTH, &mut budget, &mut found);
    }
    found.into_iter().take(FONT_SCAN_FILE_LIMIT).collect()
}

/// Canonical font roots, user directories first as fontconfig orders them.
fn system_font_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if cfg!(target_os = "linux") || cfg!(target_os = "freebsd") {
        if let Some(data) = std::env::var_os("XDG_DATA_HOME") {
            roots.push(PathBuf::from(data).join("fonts"));
        }
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            roots.push(home.join(".local/share/fonts"));
            roots.push(home.join(".fonts"));
        }
        roots.extend(
            [
                "/usr/local/share/fonts",
                "/usr/share/fonts",
                "/run/current-system/sw/share/fonts",
            ]
            .map(PathBuf::from),
        );
    } else if cfg!(target_os = "macos") {
        if let Some(home) = std::env::var_os("HOME") {
            roots.push(PathBuf::from(home).join("Library/Fonts"));
        }
        roots.extend(
            [
                "/Library/Fonts",
                "/System/Library/Fonts",
                "/System/Library/AssetsV2/com_apple_MobileAsset_Font7",
            ]
            .map(PathBuf::from),
        );
    } else if cfg!(windows) {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            roots.push(PathBuf::from(local).join("Microsoft/Windows/Fonts"));
        }
        if let Some(windir) = std::env::var_os("WINDIR") {
            roots.push(PathBuf::from(windir).join("Fonts"));
        }
    }
    // Android/iOS/consoles ship fonts at fixed paths already covered by the
    // candidate list; scanning their system roots is neither useful nor safe.
    let mut seen_roots = BTreeSet::new();
    roots
        .into_iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .filter(|root| root.is_dir() && seen_roots.insert(root.clone()))
        .collect()
}

/// Collects canonical font paths below `dir`, which must itself be canonical.
fn collect_font_files(dir: &Path, depth: usize, budget: &mut usize, files: &mut BTreeSet<PathBuf>) {
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        // Every visited entry counts, not only fonts, so deep directories
        // and trees of bitmap or Type 1 fonts stay bounded too.
        let Some(left) = budget.checked_sub(1) else {
            return;
        };
        *budget = left;
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.path();
        // Nix profiles and Debian alternatives link fonts, and whole font
        // directories, from elsewhere. Follow links to their targets: the
        // depth and entry limits bound a link back into its own tree, and
        // the canonical target dedups a font reached by two paths.
        let (path, is_dir, is_file) = if kind.is_symlink() {
            let Ok(target) = std::fs::canonicalize(&name) else {
                continue;
            };
            let (is_dir, is_file) = (target.is_dir(), target.is_file());
            (target, is_dir, is_file)
        } else {
            (name.clone(), kind.is_dir(), kind.is_file())
        };
        if is_dir {
            collect_font_files(&path, depth - 1, budget, files);
        } else if is_file && (is_font_file(&name) || is_font_file(&path)) {
            files.insert(path);
        }
    }
}

fn is_font_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "ttf" | "otf" | "ttc" | "otc"
            )
        })
}

/// Best SC-acceptable face in `path` according to [`ScFontAssessment::sc_rank`],
/// reading only collection headers, `cmap`, and (for core-passing faces) `OS/2`
/// and `name` tables.
fn best_sc_face(path: &Path, faces: &mut usize) -> Option<(u32, ScFontAssessment)> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let header = read_at(&mut file, len, 0, 12)?;
    let offsets: Vec<u64> = match ttf_parser::fonts_in_collection(&header) {
        Some(count) => read_at(
            &mut file,
            len,
            12,
            count.min(MAX_COLLECTION_FACES) as usize * 4,
        )?
        .chunks_exact(4)
        .map(|offset| u64::from(be_u32(offset)))
        .collect(),
        None => vec![0],
    };
    let mut best: Option<((u8, usize), u32, ScFontAssessment)> = None;
    for (face, offset) in offsets.into_iter().enumerate() {
        let Some(tables) = table_directory(&mut file, len, offset) else {
            continue;
        };
        let Some(cmap_loc) = table_location(&tables, b"cmap") else {
            continue;
        };
        *faces += 1;
        let Some(cmap_data) = read_at(&mut file, len, cmap_loc.0, cmap_loc.1 as usize) else {
            continue;
        };
        let Some(cmap) = ttf_parser::cmap::Table::parse(&cmap_data) else {
            continue;
        };
        let has_char = |ch: char| {
            cmap.subtables
                .into_iter()
                .any(|sub| sub.is_unicode() && sub.glyph_index(u32::from(ch)).is_some())
        };
        if !has_char('A') || !SC_CORE_COVERAGE_PROBE.iter().all(|&ch| has_char(ch)) {
            continue;
        }
        let extended_covered = SC_EXTENDED_COVERAGE_PROBE
            .iter()
            .filter(|&&ch| has_char(ch))
            .count();
        let os2 = table_location(&tables, b"OS/2")
            .and_then(|(at, size)| read_at(&mut file, len, at, size.min(256) as usize));
        let name = table_location(&tables, b"name")
            .and_then(|(at, size)| read_at(&mut file, len, at, size.min(1024 * 1024) as usize));
        let region = classify_cjk_region(os2.as_deref(), name.as_deref());
        let assessment = ScFontAssessment {
            core_covered: SC_CORE_COVERAGE_PROBE.len(),
            core_total: SC_CORE_COVERAGE_PROBE.len(),
            extended_covered,
            extended_total: SC_EXTENDED_COVERAGE_PROBE.len(),
            region,
        };
        if let Some(rank) = assessment.sc_rank()
            && best.is_none_or(|(best_rank, _, _)| rank > best_rank)
        {
            best = Some((rank, u32::try_from(face).ok()?, assessment));
            if rank == (2, SC_EXTENDED_COVERAGE_PROBE.len()) {
                break;
            }
        }
    }
    best.map(|(_, face, assessment)| (face, assessment))
}

/// The first face of the font file at `path` whose `cmap` maps every char of
/// `required` and, when `family` (lowercased) is given, whose `name` table
/// records that family. Reads only the collection header, each face's table
/// directory and the tables checked, not the whole file: glyph outlines are
/// most of a CJK font, so a miss costs a few KiB instead of megabytes. Counts
/// the faces it checks.
fn covering_face(
    path: &Path,
    family: Option<&str>,
    required: &[char],
    faces: &mut usize,
) -> Option<u32> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let header = read_at(&mut file, len, 0, 12)?;
    let offsets: Vec<u64> = match ttf_parser::fonts_in_collection(&header) {
        Some(count) => read_at(
            &mut file,
            len,
            12,
            count.min(MAX_COLLECTION_FACES) as usize * 4,
        )?
        .chunks_exact(4)
        .map(|offset| u64::from(be_u32(offset)))
        .collect(),
        None => vec![0],
    };
    // Collection faces often share one cmap; check each table once.
    let mut checked: Option<((u64, u64), bool)> = None;
    for (face, offset) in offsets.into_iter().enumerate() {
        let Some(tables) = table_directory(&mut file, len, offset) else {
            continue;
        };
        let Some(cmap) = table_location(&tables, b"cmap") else {
            continue;
        };
        *faces += 1;
        if let Some(family) = family {
            let named = table_location(&tables, b"name")
                .and_then(|(at, size)| read_at(&mut file, len, at, size as usize))
                .is_some_and(|data| names_family(&data, family));
            if !named {
                continue;
            }
        }
        let covers = match checked {
            Some((location, covers)) if location == cmap => covers,
            _ => read_at(&mut file, len, cmap.0, cmap.1 as usize)
                .is_some_and(|data| cmap_covers(&data, required)),
        };
        if covers {
            return u32::try_from(face).ok();
        }
        checked = Some((cmap, covers));
    }
    None
}

/// The table records of the face whose table directory starts at
/// `face_offset`, 16 bytes each.
fn table_directory(file: &mut File, len: u64, face_offset: u64) -> Option<Vec<u8>> {
    let directory = read_at(file, len, face_offset, 12)?;
    let tables = usize::from(u16::from_be_bytes([directory[4], directory[5]]));
    read_at(file, len, face_offset + 12, tables * 16)
}

/// Offset and length of the table `tag` among `records`. Table offsets count
/// from the start of the file, in collections too.
fn table_location(records: &[u8], tag: &[u8; 4]) -> Option<(u64, u64)> {
    records
        .chunks_exact(16)
        .find(|record| &record[..4] == tag)
        .map(|record| {
            (
                be_u32(&record[8..12]).into(),
                be_u32(&record[12..16]).into(),
            )
        })
}

/// Whether a `name` table records `family` (lowercased) as a family name
/// (name ID 1) in any language. A face carries localized family names, such
/// as both "MS Gothic" and "ＭＳ ゴシック", and GDI accepts either.
fn names_family(name: &[u8], family: &str) -> bool {
    let Some(table) = ttf_parser::name::Table::parse(name) else {
        return false;
    };
    table.names.into_iter().any(|record| {
        record.name_id == ttf_parser::name_id::FAMILY
            && record
                .to_string()
                .is_some_and(|name| name.trim().to_lowercase() == family)
    })
}

/// Mirrors ttf-parser's `Face::glyph_index`, which ab_glyph's `glyph_id`
/// uses: a char is covered when any Unicode subtable maps it to a glyph.
fn cmap_covers(cmap: &[u8], required: &[char]) -> bool {
    let Some(table) = ttf_parser::cmap::Table::parse(cmap) else {
        return false;
    };
    required.iter().all(|&ch| {
        table
            .subtables
            .into_iter()
            .any(|subtable| subtable.is_unicode() && subtable.glyph_index(u32::from(ch)).is_some())
    })
}

/// `len` bytes at `offset`, refusing ranges past the end of the file so a
/// corrupt length cannot request a huge allocation.
fn read_at(file: &mut File, file_len: u64, offset: u64, len: usize) -> Option<Vec<u8>> {
    if offset.checked_add(len as u64)? > file_len {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = vec![0; len];
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_font_and_face_fail_explicitly() {
        assert!(FontProvider::load_bytes(vec![0; 64], 0).is_err());
        assert!(FontProvider::load_file("/nonexistent/ethornell-font.ttf", 0).is_err());
    }

    #[test]
    fn coverage_reports_missing_without_process_cache() {
        let font = FontProvider::load_system_cjk_font().expect("system CJK font");
        assert!(FontProvider::missing_glyphs(&font, "A日本語中文\n").is_empty());
        assert_eq!(
            FontProvider::missing_glyphs(&font, "\u{10ffff}\u{10ffff}"),
            vec!['\u{10ffff}']
        );
        assert!(FontProvider::require_coverage(&font, "\u{10ffff}").is_err());
        assert!(FontProvider::require_coverage(&font, "日本語").is_ok());
    }

    /// A Nix-style tree: fonts and font directories linked from a store
    /// outside the root, plus a link back into the root itself.
    #[cfg(unix)]
    #[test]
    fn font_scan_follows_links_and_dedups_targets() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("ethornell-font-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join("store");
        let fonts = root.join("fonts");
        std::fs::create_dir_all(store.join("wqy")).unwrap();
        std::fs::create_dir_all(fonts.join("latin")).unwrap();
        for file in [
            fonts.join("latin/Arimo.ttf"),
            fonts.join("readme.txt"),
            store.join("DroidSansFallback.ttf"),
            store.join("wqy/wqy-zenhei.ttc"),
        ] {
            std::fs::write(file, b"").unwrap();
        }
        symlink(
            store.join("DroidSansFallback.ttf"),
            fonts.join("DroidSansFallback.ttf"),
        )
        .unwrap();
        symlink(store.join("wqy"), fonts.join("wqy")).unwrap();
        symlink(&fonts, fonts.join("loop")).unwrap();

        let files = discovered_font_files(&[std::fs::canonicalize(&fonts).unwrap()]);
        let _ = std::fs::remove_dir_all(&root);
        let names: Vec<_> = files
            .iter()
            .map(|path| path.strip_prefix(std::fs::canonicalize(&root).unwrap_or(root.clone())))
            .map(|path| path.unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "fonts/latin/Arimo.ttf",
                "store/DroidSansFallback.ttf",
                "store/wqy/wqy-zenhei.ttc"
            ]
        );
    }

    /// The header-and-cmap check must pick the same face as parsing the
    /// whole font with ab_glyph would.
    #[test]
    fn cmap_check_agrees_with_parsed_faces() {
        let files: Vec<PathBuf> = super::super::SYSTEM_CJK_FONT_CANDIDATES
            .iter()
            .filter_map(|path| std::fs::canonicalize(path).ok())
            .chain(
                discovered_font_files(&system_font_roots())
                    .into_iter()
                    .take(64),
            )
            .collect();
        assert!(!files.is_empty(), "no system font files to compare");
        for required in ["A日本語中文", "A日本語中文简体繁體", "Ag", "\u{0378}"] {
            for path in &files {
                let bytes = std::fs::read(path).unwrap();
                let parsed = (0..MAX_COLLECTION_FACES)
                    .map_while(|face| {
                        Some((face, FontProvider::load_bytes(bytes.clone(), face).ok()?))
                    })
                    .find(|(_, font)| FontProvider::missing_glyphs(font, required).is_empty())
                    .map(|(face, _)| face);
                let checked = covering_face(path, None, &required_chars(required), &mut 0);
                assert_eq!(checked, parsed, "{} for {required:?}", path.display());
            }
        }
    }

    /// A `name` table (format 0) of Windows Unicode records.
    fn name_table(records: &[(u16, u16, &str)]) -> Vec<u8> {
        let strings: Vec<Vec<u8>> = records
            .iter()
            .map(|(_, _, text)| text.encode_utf16().flat_map(u16::to_be_bytes).collect())
            .collect();
        let count = records.len() as u16;
        let mut table = Vec::new();
        for value in [0, count, 6 + 12 * count] {
            table.extend(value.to_be_bytes());
        }
        let mut offset = 0u16;
        for ((language, name_id, _), bytes) in records.iter().zip(&strings) {
            for value in [3, 1, *language, *name_id, bytes.len() as u16, offset] {
                table.extend(value.to_be_bytes());
            }
            offset += bytes.len() as u16;
        }
        strings.iter().for_each(|bytes| table.extend(bytes));
        table
    }

    #[test]
    fn family_matches_any_localized_name_without_case() {
        let table = name_table(&[
            (0x409, 1, "MS Gothic"),
            (0x411, 1, "ＭＳ ゴシック"),
            (0x409, 4, "MS Mincho"),
        ]);
        assert!(names_family(&table, &"ＭＳ ゴシック".to_lowercase()));
        assert!(names_family(&table, &"MS GOTHIC".to_lowercase()));
        // Only family names (ID 1) count, not the full name (ID 4).
        assert!(!names_family(&table, "ms mincho"));
        assert!(!names_family(&table, "ms"));
        assert!(!names_family(&[0, 0], "ms gothic"));
    }

    #[test]
    fn installed_face_is_found_by_family_name() {
        let path = super::super::SYSTEM_CJK_FONT_CANDIDATES
            .iter()
            .filter_map(|path| std::fs::canonicalize(path).ok())
            .chain(discovered_font_files(&system_font_roots()))
            .next()
            .expect("system font file");
        let bytes = std::fs::read(&path).unwrap();
        let face = ttf_parser::Face::parse(&bytes, 0).unwrap();
        let family = face
            .names()
            .into_iter()
            .find(|name| name.name_id == ttf_parser::name_id::FAMILY)
            .and_then(|name| name.to_string())
            .expect("family name");
        let mut search = SystemFontSearch::new("A");
        assert!(search.first_match(Some(&family.to_lowercase())).is_some());
        assert!(search.first_match(Some("ethornell no such face")).is_none());
        // A missing face falls back to the coverage search.
        assert!(
            FontProvider::load_system_for_text_preferring(&["Ethornell No Such Face"], "A").is_ok()
        );
    }

    #[test]
    fn truncated_or_corrupt_font_headers_are_rejected() {
        let dir = std::env::temp_dir().join(format!("ethornell-font-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut huge_collection = b"ttcf\0\x01\0\0\xff\xff\xff\xff".to_vec();
        huge_collection.extend([0; 8]);
        let mut cmap_past_end = vec![0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        cmap_past_end.extend(b"cmap\0\0\0\0\0\0\0\x1c\x7f\xff\xff\xff");
        for (name, bytes) in [
            ("empty.ttf", Vec::new()),
            ("short.ttf", b"\0\x01\0\0".to_vec()),
            ("collection.ttc", huge_collection),
            ("cmap.ttf", cmap_past_end),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(covering_face(&path, None, &['A'], &mut 0), None, "{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_ttc_face_and_invalid_index_are_respected() {
        let path = super::super::SYSTEM_CJK_FONT_CANDIDATES
            .iter()
            .find(|path| Path::new(path).is_file())
            .expect("system font file");
        let bytes = std::fs::read(path).unwrap();
        assert!(FontProvider::load_bytes(bytes.clone(), 0).is_ok());
        assert!(FontProvider::load_bytes(bytes, u32::MAX).is_err());
    }

    fn build_synthetic_ttf_with_meta(
        chars: &str,
        advance_width: u16,
        os2_cp1: Option<u32>,
        family_name: Option<&str>,
    ) -> Vec<u8> {
        let mut unique: Vec<u32> = chars
            .chars()
            .map(u32::from)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        unique.sort_unstable();

        let mut cmap = Vec::new();
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&3u16.to_be_bytes());
        cmap.extend_from_slice(&10u16.to_be_bytes());
        cmap.extend_from_slice(&12u32.to_be_bytes());
        let sub_len = 16u32 + (unique.len() as u32) * 12;
        cmap.extend_from_slice(&12u16.to_be_bytes());
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&sub_len.to_be_bytes());
        cmap.extend_from_slice(&0u32.to_be_bytes());
        cmap.extend_from_slice(&(unique.len() as u32).to_be_bytes());
        for cp in unique {
            cmap.extend_from_slice(&cp.to_be_bytes());
            cmap.extend_from_slice(&cp.to_be_bytes());
            cmap.extend_from_slice(&1u32.to_be_bytes());
        }

        let mut glyf = Vec::new();
        glyf.extend_from_slice(&1i16.to_be_bytes());
        for bound in [100i16, 100, 700, 700] {
            glyf.extend_from_slice(&bound.to_be_bytes());
        }
        glyf.extend_from_slice(&3u16.to_be_bytes());
        glyf.extend_from_slice(&0u16.to_be_bytes());
        glyf.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
        for dx in [100i16, 600, 0, -600] {
            glyf.extend_from_slice(&dx.to_be_bytes());
        }
        for dy in [100i16, 0, 600, 0] {
            glyf.extend_from_slice(&dy.to_be_bytes());
        }
        assert_eq!(glyf.len(), 34);

        let mut head = vec![0u8; 54];
        head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
        head[18..20].copy_from_slice(&1000u16.to_be_bytes());
        head[36..38].copy_from_slice(&100i16.to_be_bytes());
        head[38..40].copy_from_slice(&100i16.to_be_bytes());
        head[40..42].copy_from_slice(&700i16.to_be_bytes());
        head[42..44].copy_from_slice(&700i16.to_be_bytes());

        let mut hhea = vec![0u8; 36];
        hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        hhea[4..6].copy_from_slice(&880i16.to_be_bytes());
        hhea[6..8].copy_from_slice(&(-120i16).to_be_bytes());
        hhea[10..12].copy_from_slice(&advance_width.to_be_bytes());
        hhea[34..36].copy_from_slice(&2u16.to_be_bytes());

        let mut hmtx = Vec::with_capacity(8);
        hmtx.extend_from_slice(&advance_width.to_be_bytes());
        hmtx.extend_from_slice(&0i16.to_be_bytes());
        hmtx.extend_from_slice(&advance_width.to_be_bytes());
        hmtx.extend_from_slice(&100i16.to_be_bytes());

        let mut loca = Vec::with_capacity(6);
        for offset in [0u16, 0, (glyf.len() / 2) as u16] {
            loca.extend_from_slice(&offset.to_be_bytes());
        }

        let mut maxp = vec![0u8; 32];
        maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        maxp[4..6].copy_from_slice(&2u16.to_be_bytes());
        maxp[6..8].copy_from_slice(&4u16.to_be_bytes());
        maxp[8..10].copy_from_slice(&1u16.to_be_bytes());

        let mut post = vec![0u8; 32];
        post[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());

        let mut tables: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"cmap", cmap),
            (b"glyf", glyf),
            (b"head", head),
            (b"hhea", hhea),
            (b"hmtx", hmtx),
            (b"loca", loca),
            (b"maxp", maxp),
            (b"post", post),
        ];
        if let Some(cp1) = os2_cp1 {
            let mut os2 = vec![0u8; 96];
            os2[0..2].copy_from_slice(&3u16.to_be_bytes()); // OS/2 version 3
            os2[78..82].copy_from_slice(&cp1.to_be_bytes());
            tables.push((b"OS/2", os2));
        }
        if let Some(name) = family_name {
            tables.push((b"name", name_table(&[(0x409, 1, name), (0x409, 4, name)])));
        }
        tables.sort_by_key(|(tag, _)| **tag);

        let num_tables = tables.len() as u16;
        let mut out = Vec::new();
        out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        out.extend_from_slice(&num_tables.to_be_bytes());
        out.extend_from_slice(&128u16.to_be_bytes());
        out.extend_from_slice(&3u16.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());

        let mut offset = 12usize + tables.len() * 16;
        for (tag, data) in &tables {
            out.extend_from_slice(*tag);
            out.extend_from_slice(&0u32.to_be_bytes());
            out.extend_from_slice(&(offset as u32).to_be_bytes());
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            offset += (data.len() + 3) & !3;
        }
        for (_, data) in &tables {
            out.extend_from_slice(data);
            while out.len() % 4 != 0 {
                out.push(0);
            }
        }
        out
    }

    fn build_synthetic_ttf(chars: &str, advance_width: u16) -> Vec<u8> {
        build_synthetic_ttf_with_meta(chars, advance_width, None, None)
    }

    fn build_synthetic_ttc(faces: &[Vec<u8>]) -> Vec<u8> {
        let header_len = 12 + faces.len() * 4;
        let mut offsets = Vec::with_capacity(faces.len());
        let mut cursor = header_len;
        for face in faces {
            offsets.push(cursor);
            cursor += (face.len() + 3) & !3;
        }
        let mut out = Vec::with_capacity(cursor);
        out.extend_from_slice(b"ttcf");
        out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        out.extend_from_slice(&(faces.len() as u32).to_be_bytes());
        for &off in &offsets {
            out.extend_from_slice(&(off as u32).to_be_bytes());
        }
        for (face, &base) in faces.iter().zip(&offsets) {
            let mut shifted = face.clone();
            let count = u16::from_be_bytes([shifted[4], shifted[5]]) as usize;
            for i in 0..count {
                let rec = 12 + i * 16;
                let table_off =
                    u32::from_be_bytes(shifted[rec + 8..rec + 12].try_into().unwrap());
                shifted[rec + 8..rec + 12]
                    .copy_from_slice(&(table_off + base as u32).to_be_bytes());
            }
            out.extend_from_slice(&shifted);
            while out.len() % 4 != 0 {
                out.push(0);
            }
        }
        out
    }

    #[test]
    fn graded_sc_probe_and_region_assessment_handle_partial_jp_and_ttc_correctly() {
        assert_eq!(SC_CORE_COVERAGE_PROBE.len(), 20);
        assert_eq!(SC_EXTENDED_COVERAGE_PROBE.len(), 4);
        assert_eq!(SC_COVERAGE_PROBE.len(), 24);
        let core_str: String = SC_CORE_COVERAGE_PROBE.iter().collect();
        let probe_str: String = SC_COVERAGE_PROBE.iter().collect();

        // 1. Neutral synthetic full SC (20/20 core + 4/4 extended) passes.
        let full_sc = FontProvider::load_bytes(
            build_synthetic_ttf(&format!("A{probe_str}鱼烧"), 900),
            0,
        )
        .unwrap();
        let full_assess = assess_sc_font(&full_sc);
        assert!(font_supports_sc(&full_sc));
        assert_eq!(full_assess.region, CjkFontRegion::Neutral);
        assert_eq!(full_assess.sc_rank(), Some((1, 4)));

        // 2. Graded probe: 20/20 core SC + missing rare extended chars (鲷/邋)
        // STILL PASSES (fallback handles rare glyphs cleanly with zero tofu!).
        let partial_sc = FontProvider::load_bytes(
            build_synthetic_ttf(&format!("A{core_str}遢骤鱼烧"), 850),
            0,
        )
        .unwrap();
        let partial_assess = assess_sc_font(&partial_sc);
        assert!(font_supports_sc(&partial_sc));
        assert_eq!(partial_assess.core_covered, 20);
        assert_eq!(partial_assess.extended_covered, 2);
        assert_eq!(partial_assess.sc_rank(), Some((1, 2)));
        assert!(full_assess.sc_rank() > partial_assess.sc_rank());

        // 3. Missing ANY core SC char (e.g. '这') MUST FAIL.
        let missing_core_str: String = SC_COVERAGE_PROBE
            .iter()
            .copied()
            .filter(|&ch| ch != '这')
            .collect();
        let missing_core = FontProvider::load_bytes(
            build_synthetic_ttf(&format!("A{missing_core_str}"), 840),
            0,
        )
        .unwrap();
        assert!(!font_supports_sc(&missing_core));
        assert_eq!(assess_sc_font(&missing_core).sc_rank(), None);

        // 4. JP-only cmap fails.
        let jp_only =
            FontProvider::load_bytes(build_synthetic_ttf("A日本語あいう漢字", 800), 0).unwrap();
        assert!(!font_supports_sc(&jp_only));

        // 5. JP OS/2 codepage bit (CP932 without CP936) MUST BE REJECTED even when
        // all 24 SC probe codepoints are present in cmap!
        let jp_os2_all24_bytes = build_synthetic_ttf_with_meta(
            &format!("A{probe_str}"),
            810,
            Some(OS2_CP_JIS_JP),
            None,
        );
        let jp_os2_all24 = FontProvider::load_bytes(jp_os2_all24_bytes, 0).unwrap();
        assert_eq!(assess_sc_font(&jp_os2_all24).region, CjkFontRegion::NonScCjk);
        assert!(!font_supports_sc(&jp_os2_all24));

        // 6. JP-named pan-CJK face (like Noto Sans CJK JP, which sets BOTH JP and SC
        // OS/2 bits and covers all 24 codepoints!) MUST BE REJECTED as SC primary!
        let noto_jp_bytes = build_synthetic_ttf_with_meta(
            &format!("A{probe_str}"),
            820,
            Some(OS2_CP_JIS_JP | OS2_CP_SC | OS2_CP_KR),
            Some("Noto Sans CJK JP"),
        );
        let noto_jp = FontProvider::load_bytes(noto_jp_bytes.clone(), 0).unwrap();
        assert_eq!(assess_sc_font(&noto_jp).region, CjkFontRegion::NonScCjk);
        assert!(!font_supports_sc(&noto_jp));

        // 7. KR and TC named faces covering all 24 chars are also rejected.
        for non_sc_name in ["Noto Sans CJK KR", "Noto Sans CJK TC", "MS Gothic", "Yu Gothic"] {
            let bytes = build_synthetic_ttf_with_meta(
                &format!("A{probe_str}"),
                825,
                Some(OS2_CP_JIS_JP | OS2_CP_SC),
                Some(non_sc_name),
            );
            let font = FontProvider::load_bytes(bytes, 0).unwrap();
            assert!(
                !font_supports_sc(&font),
                "{non_sc_name} must not be accepted as SC primary"
            );
        }

        // 8. SC-tagged face outranks Neutral face even with fewer extended glyphs,
        // and SC-tagged full extended beats SC-tagged partial extended.
        let sc_partial_bytes = build_synthetic_ttf_with_meta(
            &format!("A{core_str}"),
            910,
            Some(OS2_CP_SC),
            Some("Custom SC Font"),
        );
        let sc_full_bytes = build_synthetic_ttf_with_meta(
            &format!("A{probe_str}"),
            940,
            Some(OS2_CP_JIS_JP | OS2_CP_SC | OS2_CP_KR),
            Some("Noto Sans CJK SC"),
        );
        assert!(
            assess_sc_font_bytes(&sc_full_bytes, 0).unwrap().sc_rank()
                > assess_sc_font_bytes(&sc_partial_bytes, 0).unwrap().sc_rank()
        );
        assert!(
            assess_sc_font_bytes(&sc_partial_bytes, 0).unwrap().sc_rank()
                > full_assess.sc_rank()
        );

        // 9. Multi-face TTC mimicking NotoSansCJK.ttc:
        // face 0 = Noto Sans CJK JP (covers all 24 chars!),
        // face 1 = Neutral partial SC,
        // face 2 = Noto Sans CJK SC (covers all 24 chars) -> MUST select face 2!
        let ttc_bytes = build_synthetic_ttc(&[
            noto_jp_bytes,
            build_synthetic_ttf(&format!("A{core_str}"), 880),
            sc_full_bytes,
        ]);
        let (selected, selected_index, selected_assess) =
            FontProvider::load_bytes_preferring_sc_assessed(ttc_bytes).unwrap();
        assert_eq!(selected_index, 2);
        assert_eq!(selected_assess.region, CjkFontRegion::SimplifiedChinese);
        assert_eq!(selected_assess.sc_rank(), Some((2, 4)));
        assert!(font_supports_sc(&selected));
        assert_eq!(selected.h_advance_unscaled(selected.glyph_id('鲷')), 940.0);

        // 10. System SC font search succeeds on host with CJK fonts and selects an SC-acceptable face.
        if let Ok(sys_sc) = FontProvider::load_system_sc_font() {
            assert!(font_supports_sc(&sys_sc));
        }
    }
}
