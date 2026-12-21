use crate::{NativeRuntimeProfile, file_policy};
use ethornell_archive::ResourceManager;
use ethornell_core::Result;
use ethornell_script::{
    BpOpcode, BpOperand, BpProgram,
    calls::{instruction_call_key, known_call_arg_count},
    native_abi::{NativeAbiExtensions, NativeAbiProfile, lookup_profile_with_extensions},
    parse_bp_program_profile,
};
use ethornell_vm::{VmRunReport, VmStopReason};
use std::{
    io::{self, Write},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

// Bump when the selection rules or relevant API set contracts change.
const ANALYSIS_REVISION: &[u8] = b"ethornell-bp-api-set-v2";

const LEGACY_SYS80_EXTENSIONS: NativeAbiExtensions = NativeAbiExtensions {
    sys80_ec_legacy: true,
    bp6c_pushes_width: false,
    bp69_wide_compare: false,
    sys80_03: false,
    sys80_3a_void: false,
    sys80_dc_void: false,
    sys80_ec: false,
    sys81_01: false,
    sys81_02: false,
    sys81_03: false,
    sys81_29_single_arg: false,
    sys81_34: false,
    sys81_window_geometry: false,
    sys81_sentences: false,
    sys81_80: false,
    sys81_8c: false,
    sys81_b8: false,
    graph90_cd_two_arg: false,
    graph91_04: false,
    graph91_0a: false,
    graph91_mf_movie: false,
    graph92_0e: false,
    graph92_94: false,
    graph92_95: false,
    user_b0_2a: false,
    user_b0_inspector: false,
    user_b0_c5: false,
    user_b0_c6: false,
    user_b0_c8: false,
};

const EMPTY_EXTENSIONS: NativeAbiExtensions = NativeAbiExtensions {
    sys80_ec_legacy: false,
    ..LEGACY_SYS80_EXTENSIONS
};

const API_SETS: &[(&str, NativeAbiProfile, NativeAbiExtensions)] = &[
    ("tayutama", NativeAbiProfile::Tayutama, EMPTY_EXTENSIONS),
    (
        "tayutama-legacy-sys80",
        NativeAbiProfile::Tayutama,
        LEGACY_SYS80_EXTENSIONS,
    ),
    ("amachoco", NativeAbiProfile::Amachoco, EMPTY_EXTENSIONS),
    ("anipani", NativeAbiProfile::Anipani, EMPTY_EXTENSIONS),
    ("houkago-fd", NativeAbiProfile::HoukagoFd, EMPTY_EXTENSIONS),
    (
        "harem-kingdom",
        NativeAbiProfile::HaremKingdom,
        EMPTY_EXTENSIONS,
    ),
    ("modern", NativeAbiProfile::Modern, EMPTY_EXTENSIONS),
    (
        "modern-fused",
        NativeAbiProfile::ModernFused,
        EMPTY_EXTENSIONS,
    ),
];

fn runtime_profile(abi: NativeAbiProfile, abi_extensions: NativeAbiExtensions) -> NativeRuntimeProfile {
    let modern_pointer_tags = matches!(
        abi,
        NativeAbiProfile::Modern | NativeAbiProfile::ModernFused
    );
    if modern_pointer_tags || abi == NativeAbiProfile::HoukagoFd {
        NativeRuntimeProfile {
            abi,
            abi_extensions,
            se_channels: 128,
            modern_gradient_blur: true,
            modern_pointer_tags,
            main_code_bytes: 0x800000,
            main_data_bytes: 0x400000,
            ..NativeRuntimeProfile::default()
        }
    } else {
        NativeRuntimeProfile {
            abi,
            abi_extensions,
            ..NativeRuntimeProfile::default()
        }
    }
}

struct Fingerprint(u64);

impl Fingerprint {
    fn new() -> Self {
        let mut hash = Self(0xcbf29ce484222325);
        hash.add(ANALYSIS_REVISION);
        hash
    }

    fn add(&mut self, bytes: &[u8]) {
        for byte in (bytes.len() as u64)
            .to_le_bytes()
            .into_iter()
            .chain(bytes.iter().copied())
        {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    }

    fn filename(&self) -> String {
        format!("api-profile-{:016x}.toml", self.0)
    }
}

enum ProfileCache {
    Hosted(file_policy::FilePolicy),
    Desktop(PathBuf),
}

impl ProfileCache {
    fn open() -> Option<Self> {
        if let Some(policy) = file_policy::active() {
            return Some(Self::Hosted(policy));
        }
        let root = if cfg!(target_os = "windows") {
            PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Ethornell")
        } else if cfg!(target_os = "macos") {
            PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support/Ethornell")
        } else if cfg!(any(target_os = "linux", target_os = "freebsd")) {
            std::env::var_os("XDG_STATE_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .or_else(|| {
                    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
                })?
                .join("ethornell")
        } else {
            return None;
        };
        Some(Self::Desktop(root.join("api-profiles")))
    }

    fn read(&self, name: &str) -> Option<(NativeAbiProfile, NativeAbiExtensions)> {
        let bytes = match self {
            Self::Hosted(policy) => policy.read_user(name),
            Self::Desktop(root) => std::fs::read(root.join(name)),
        }
        .ok()?;
        let document = std::str::from_utf8(&bytes)
            .ok()?
            .parse::<toml_edit::DocumentMut>()
            .ok()?;
        let id = document.get("api-set")?.as_str()?;
        API_SETS
            .iter()
            .find(|&&(name, _, _)| name == id)
            .map(|&(_, abi, ext)| (abi, ext))
    }

    fn write(&self, name: &str, api_set: &str) -> io::Result<()> {
        let contents = format!("api-set = \"{api_set}\"\n");
        let root = match self {
            Self::Hosted(policy) => {
                #[cfg(hosted_files)]
                return policy.write_profile_cache(name, contents.as_bytes());
                #[cfg(not(hosted_files))]
                return policy.atomic_write(name, contents.as_bytes());
            }
            Self::Desktop(root) => root,
        };
        std::fs::create_dir_all(root)?;
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let temp = root.join(format!(
            ".{name}-{}-{}.tmp",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed),
        ));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let written = file
            .write_all(contents.as_bytes())
            .and_then(|()| file.sync_all());
        drop(file);
        let result = written.and_then(|()| std::fs::rename(&temp, root.join(name)));
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }
}

pub(super) struct PendingProfile {
    cache: ProfileCache,
    filename: String,
    api_set: &'static str,
}

impl PendingProfile {
    pub(super) fn finish_startup(&self, report: &VmRunReport) -> bool {
        match report.stop_reason {
            VmStopReason::UnknownOpcode
            | VmStopReason::UnknownDispatch
            | VmStopReason::Error
            | VmStopReason::WatchdogExceeded
            | VmStopReason::InterpreterTerminated => true,
            VmStopReason::Completed
            | VmStopReason::WaitingForInput
            | VmStopReason::WaitingForInputOrTime
                if report.steps > 0 && report.stubs.is_empty() =>
            {
                if let Err(error) = self.cache.write(&self.filename, self.api_set) {
                    tracing::warn!(%error, "could not save BP API set");
                }
                true
            }
            _ => false,
        }
    }
}

pub(super) fn detect(
    manager: &ResourceManager,
    bootstrap_name: &str,
    bootstrap: &[u8],
) -> Result<Option<(NativeRuntimeProfile, Option<PendingProfile>)>> {
    let mut scripts = manager
        .entries_matching(|name| {
            name.rsplit_once('.')
                .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("_bp"))
        })
        .collect::<Vec<_>>();
    scripts.sort_by(|a, b| (&a.archive_path, &a.entry_name).cmp(&(&b.archive_path, &b.entry_name)));

    let cache = ProfileCache::open();
    let mut hash = Fingerprint::new();
    hash.add(bootstrap_name.as_bytes());
    hash.add(bootstrap);
    for script in &scripts {
        let path = script
            .archive_path
            .strip_prefix(&manager.archives().root)
            .unwrap_or(&script.archive_path);
        // Use archive-relative names and the decoded bytes used by the VM.
        let name = path.to_string_lossy().replace('\\', "/");
        hash.add(name.as_bytes());
        hash.add(script.entry_name.as_bytes());
        hash.add(&manager.read_by_entry_decoded(script)?);
    }
    let filename = hash.filename();
    if let Some((abi, ext)) = cache.as_ref().and_then(|cache| cache.read(&filename)) {
        tracing::info!(?abi, ?ext, "using saved BP API set");
        return Ok(Some((runtime_profile(abi, ext), None)));
    }

    let mut candidates = API_SETS.to_vec();
    retain_candidates(&mut candidates, bootstrap_name, bootstrap, true);
    for script in scripts {
        if candidates.is_empty() {
            break;
        }
        let bytes = manager.read_by_entry_decoded(&script)?;
        retain_candidates(&mut candidates, &script.entry_name, &bytes, false);
    }
    let [(api_set, abi, ext)] = candidates.as_slice() else {
        tracing::warn!(?candidates, "BP analysis could not select a unique API set");
        return Ok(None);
    };
    tracing::info!(api_set, "selected API set from BP scripts");
    Ok(Some((
        runtime_profile(*abi, *ext),
        cache.map(|cache| PendingProfile {
            cache,
            filename,
            api_set,
        }),
    )))
}

/// Check whether a candidate `(abi, ext)` profile is structurally compatible
/// with the game's bootstrap and `._bp` modules (zero unknown/incompatible
/// instructions or stack underflows). Used to disambiguate directories that
/// ship multiple Ethornell executables (for example, original + backported or
/// localized launchers).
pub(super) fn is_profile_compatible_with_scripts(
    manager: &ResourceManager,
    bootstrap_name: &str,
    bootstrap: &[u8],
    abi: NativeAbiProfile,
    ext: NativeAbiExtensions,
) -> Result<bool> {
    let mut candidates = vec![("candidate", abi, ext)];
    retain_candidates(&mut candidates, bootstrap_name, bootstrap, true);
    if candidates.is_empty() {
        return Ok(false);
    }
    let mut scripts = manager
        .entries_matching(|name| {
            name.rsplit_once('.')
                .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("_bp"))
        })
        .collect::<Vec<_>>();
    scripts.sort_by(|a, b| (&a.archive_path, &a.entry_name).cmp(&(&b.archive_path, &b.entry_name)));
    for script in scripts {
        let bytes = manager.read_by_entry_decoded(&script)?;
        retain_candidates(&mut candidates, &script.entry_name, &bytes, false);
        if candidates.is_empty() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn retain_candidates(
    candidates: &mut Vec<(&'static str, NativeAbiProfile, NativeAbiExtensions)>,
    script: &str,
    bytes: &[u8],
    bootstrap: bool,
) {
    let mut legacy = None;
    let mut fused = None;
    candidates.retain(|&(id, abi, ext)| {
        // Only the fused profile changes the parser's instruction boundaries.
        let program = if abi == NativeAbiProfile::ModernFused {
            &mut fused
        } else {
            &mut legacy
        };
        let program = program.get_or_insert_with(|| parse_bp_program_profile(None, bytes, abi));
        if let Some(offset) = incompatible_instruction(program, abi, ext, bootstrap) {
            tracing::debug!(
                api_set = id,
                script,
                offset,
                "BP instruction rejected API set"
            );
            return false;
        }
        true
    });
}

fn incompatible_instruction(
    program: &BpProgram,
    abi: NativeAbiProfile,
    ext: NativeAbiExtensions,
    bootstrap: bool,
) -> Option<u64> {
    let fused = abi == NativeAbiProfile::ModernFused;
    let mut entry_stack = bootstrap.then_some(0usize);
    for instruction in program.instructions.iter() {
        let code = instruction.opcode.code();
        if matches!(instruction.opcode, BpOpcode::Unknown(_))
            || instruction.warning.as_ref().is_some_and(|warning| warning.starts_with("truncated"))
            || (!fused && matches!(code, 0xd4..=0xd8 | 0xda..=0xdf | 0xe2 | 0xe8..=0xea |
                0xf0..=0xf2 | 0xf4..=0xf5 | 0xf7..=0xfb))
            || (matches!(code, 0x13 | 0x15 | 0x37 | 0x3b | 0xdc..=0xdf | 0xee)
                && instruction.operands.iter().any(|operand| {
                    matches!(operand, BpOperand::Offset(target) if !program.labels.contains_key(target))
                }))
        {
            return Some(instruction.offset);
        }
        let selector = instruction_call_key(instruction)
            .map(|key| (key.group, key.id))
            .or_else(|| match (code, instruction.operands.first()) {
                (0xd0, Some(BpOperand::U8(id))) => Some((code, u16::from(*id))),
                (0x7f, Some(BpOperand::U8(id))) if fused => Some((code, u16::from(*id))),
                _ => None,
            });
        let effect = if let Some((group, id)) = selector {
            if let Some(contract) = lookup_profile_with_extensions(abi, ext, group, id) {
                (!contract.installs_procedure).then_some((contract.argc, contract.stack_outputs))
            } else if known_call_arg_count(group, id).is_some()
                && !API_SETS
                    .iter()
                    .any(|&(_, candidate, cand_ext)| {
                        lookup_profile_with_extensions(candidate, cand_ext, group, id).is_some()
                    })
            {
                // Calls with legacy corrections remain available, but their
                // stack effects do not establish a profile.
                None
            } else {
                return Some(instruction.offset);
            }
        } else {
            match code {
                0x00..=0x02 | 0x04..=0x06 => Some((0, 1)),
                0x08 => Some((1, 1)),
                0x09 => Some((2, 1)),
                _ => None,
            }
        };
        // Only the straight-line startup prefix has a known incoming operand
        // stack. Leave dynamic control flow and procedure results to the VM.
        if let (Some(depth), Some((pops, pushes))) = (entry_stack, effect) {
            let Some(depth) = depth.checked_sub(pops) else {
                return Some(instruction.offset);
            };
            entry_stack = Some(depth + pushes);
        } else {
            entry_stack = None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_evidence_selects_an_api_set_only_when_unique() {
        let mut candidates = API_SETS.to_vec();
        retain_candidates(&mut candidates, "ipl._bp", &[0x17], true);
        assert_eq!(candidates, API_SETS);

        // Graph91:0A has the same ABI in several profiles.
        let raster_option = [0x00, 1, 0x00, 2, 0x91, 0x0a, 0x17];
        retain_candidates(&mut candidates, "ipl._bp", &raster_option, true);
        assert!(candidates.len() > 1);
        assert!(
            !candidates
                .iter()
                .any(|(_, abi, _)| *abi == NativeAbiProfile::Tayutama)
        );

        // The later module requires a fused frame opcode.
        retain_candidates(&mut candidates, "title._bp", &[0xd4, 0, 0, 0x17], false);
        assert_eq!(
            candidates,
            [("modern-fused", NativeAbiProfile::ModernFused, EMPTY_EXTENSIONS)]
        );
    }

    #[test]
    fn script_evidence_selects_legacy_sys80_uniquely_when_80_ef_is_present() {
        let mut candidates = API_SETS.to_vec();
        // Legacy BGI 1.546..1.588 scrsys._bp invokes 80:ED (1->1), 80:EE (0->1), 80:EF (1->1).
        let script = [
            0x00, 0, 0x80, 0xed, // 80:ED
            0x80, 0xee,          // 80:EE
            0x00, 1, 0x80, 0xef, // 80:EF
            0x17,
        ];
        retain_candidates(&mut candidates, "scrsys._bp", &script, false);
        assert_eq!(
            candidates,
            [(
                "tayutama-legacy-sys80",
                NativeAbiProfile::Tayutama,
                LEGACY_SYS80_EXTENSIONS
            )]
        );
    }

    #[cfg(fd_policy)]
    #[test]
    fn runtime_saves_only_the_api_set_and_reads_it_back_for_the_same_scripts() {
        use crate::{RuntimeEngine, text_encoding::GameEncodings};

        let root =
            std::env::temp_dir().join(format!("ethornell-api-profile-{}", std::process::id()));
        let resource = root.join("resource");
        let user = root.join("user");
        std::fs::create_dir_all(&resource).unwrap();
        std::fs::create_dir_all(&user).unwrap();
        let path = resource.join("sysprg.arc");
        let write_archive = |script: &[u8]| {
            let mut archive = b"PackFile    ".to_vec();
            archive.extend_from_slice(&1u32.to_le_bytes());
            let mut record = [0u8; 32];
            record[..9].copy_from_slice(b"title._bp");
            record[20..24].copy_from_slice(&(script.len() as u32).to_le_bytes());
            archive.extend_from_slice(&record);
            archive.extend_from_slice(script);
            std::fs::write(&path, archive).unwrap();
        };
        write_archive(&[0x17]);
        let policy = file_policy::FilePolicy::new(&resource, &user).unwrap();
        let manager = ResourceManager::open_game(&resource).unwrap();
        let bootstrap = [0xd4, 0, 0, 0x17];
        let label = "system.arc:ipl._bp";
        file_policy::scope(&policy, || {
            let mut runtime = RuntimeEngine::new(
                label,
                &bootstrap,
                manager.clone(),
                resource.clone(),
                false,
                true,
                false,
                GameEncodings::default(),
            )
            .unwrap();
            let pending = runtime.pending_api_profile.as_ref().unwrap();
            let filename = pending.filename.clone();
            assert_eq!(
                runtime.vm.native_abi_profile(),
                NativeAbiProfile::ModernFused
            );
            assert!(!user.join(&filename).exists());
            assert_eq!(runtime.tick_vm().stop_reason, VmStopReason::Completed);
            assert!(runtime.pending_api_profile.is_none());
            assert_eq!(
                std::fs::read_to_string(user.join(&filename)).unwrap(),
                "api-set = \"modern-fused\"\n"
            );

            let (cached, pending) = detect(&manager, label, &bootstrap).unwrap().unwrap();
            assert_eq!(cached.abi, NativeAbiProfile::ModernFused);
            assert!(pending.is_none());
            assert_eq!(std::fs::read_dir(&resource).unwrap().count(), 1);

            write_archive(&[0x00, 1, 0x17]);
            let patched = ResourceManager::open_game(&resource).unwrap();
            let (_, pending) = detect(&patched, label, &bootstrap).unwrap().unwrap();
            assert_ne!(pending.unwrap().filename, filename);
        });
        std::fs::remove_dir_all(&root).unwrap();
    }
}
