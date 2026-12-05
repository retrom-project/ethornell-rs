//! Detects BGI's session-ephemeral "Return to Previous Choice" scratch slots
//! (`前の選択肢に戻る`) without hardcoding slot numbers.
//!
//! Across BGI titles, `scrdrv._bp` unconditionally purges a consecutive pair of
//! absent numbered save slots `(N, N + 1)` via `Sys80:33 DeleteFile` when
//! entering scenario execution (e.g. `100/101`, `120/121`, `150/151`, `204/205`,
//! `280/281`, varying per game). `scrsys._bp` then stages choice-back snapshots
//! into that pair during every choice menu (including pre-title language
//! selection). Those files are never shown in `usdtwnd._bp` or scanned by
//! `userdata._bp`, yet keeping them in the in-memory hosted `user_tree` keeps
//! in-session "Return to Previous Choice" working while skipping
//! [`UserStore::persist`] prevents premature cloud saves and black screenshots.

use std::collections::BTreeSet;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct NumberedSaveSlot {
    /// Folded path prefix before the trailing numeric slot digits, including
    /// any directory prefix (e.g. `"userdata/amairochocolate"` for
    /// `"userdata/amairochocolate2100.sud"`).
    pub prefix: String,
    /// Trailing numeric slot value parsed from the filename stem.
    pub num: u64,
    /// Lowercase save-slot extension (`sud`, `sad`, `sah`, `bud`, `qsd`, `sav`).
    pub ext: String,
    /// Folded path without the `.ext` suffix, preserving zero-padding so
    /// companion files (e.g. `.sah`/`.sad`) share the same stem.
    pub stem: String,
}

/// Parses a folded relative user path (`/`-separated, ASCII-lowercased) as a
/// numbered BGI save slot.
pub(crate) fn parse_numbered_save_slot(folded_key: &str) -> Option<NumberedSaveSlot> {
    let (stem, ext) = folded_key.rsplit_once('.')?;
    if !matches!(ext, "sud" | "sad" | "sah" | "bud" | "qsd" | "sav") {
        return None;
    }
    let leaf_start = stem.rfind('/').map_or(0, |index| index + 1);
    let leaf = &stem[leaf_start..];
    let trailing_digits = leaf
        .bytes()
        .rev()
        .take_while(u8::is_ascii_digit)
        .count();
    if trailing_digits == 0 {
        return None;
    }
    let digit_start = stem.len() - trailing_digits;
    let num = stem[digit_start..].parse::<u64>().ok()?;
    Some(NumberedSaveSlot {
        prefix: stem[..digit_start].to_string(),
        num,
        ext: ext.to_string(),
        stem: stem.to_string(),
    })
}

#[derive(Debug)]
struct PendingScratchRun {
    prefix: String,
    ext: String,
    first_num: u64,
    last_num: u64,
    step: Option<i8>,
    stems: Vec<String>,
    /// Set once an existing file or a 3rd+ consecutive slot is observed in the
    /// same contiguous sequence, keeping bulk "delete all saves" sweeps from
    /// ever committing a trailing 2-slot slice as ephemeral.
    invalidated: bool,
}

/// Per-session tracker for BGI ephemeral choice-back scratch slots.
#[derive(Default, Debug)]
pub(crate) struct EphemeralScratchTracker {
    pending: Option<PendingScratchRun>,
    ephemeral_stems: BTreeSet<String>,
}

#[cfg_attr(not(hosted_files), allow(dead_code))]
impl EphemeralScratchTracker {
    /// Observes a `FilePolicy::delete` attempt on `folded_key` (`existed` is
    /// whether the file was present in the user tree before deletion).
    pub(crate) fn observe_delete(&mut self, folded_key: &str, existed: bool) {
        let Some(slot) = parse_numbered_save_slot(folded_key) else {
            self.flush_pending();
            return;
        };
        if self.ephemeral_stems.contains(&slot.stem) {
            self.flush_pending();
            return;
        }
        if let Some(pending) = &mut self.pending {
            if pending.prefix == slot.prefix && pending.ext == slot.ext {
                let delta = if slot.num == pending.last_num.saturating_add(1)
                    && slot.num > pending.last_num
                {
                    Some(1i8)
                } else if pending.last_num == slot.num.saturating_add(1)
                    && pending.last_num > slot.num
                {
                    Some(-1i8)
                } else {
                    None
                };
                if let Some(step) = delta
                    && pending.step.is_none_or(|existing| existing == step)
                {
                    pending.step = Some(step);
                    pending.last_num = slot.num;
                    if existed || pending.invalidated || pending.stems.len() >= 2 {
                        pending.invalidated = true;
                        pending.stems.clear();
                    } else {
                        pending.stems.push(slot.stem);
                    }
                    return;
                }
            }
        }
        self.flush_pending();
        self.pending = Some(PendingScratchRun {
            prefix: slot.prefix,
            ext: slot.ext,
            first_num: slot.num,
            last_num: slot.num,
            step: None,
            stems: if existed { Vec::new() } else { vec![slot.stem] },
            invalidated: existed,
        });
    }

    /// Commits a pending run iff it consists of an exact 2-slot consecutive
    /// absent-delete pair with slot numbers strictly above zero.
    pub(crate) fn flush_pending(&mut self) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        if !pending.invalidated
            && pending.stems.len() == 2
            && pending.first_num.min(pending.last_num) > 0
        {
            for stem in pending.stems {
                self.ephemeral_stems.insert(stem);
            }
        }
    }

    /// Returns whether `folded_key` belongs to an already-committed ephemeral
    /// scratch stem without disturbing an in-progress delete sequence.
    pub(crate) fn is_known_ephemeral(&self, folded_key: &str) -> bool {
        parse_numbered_save_slot(folded_key)
            .is_some_and(|slot| self.ephemeral_stems.contains(&slot.stem))
    }

    /// Flushes any pending delete run and reports whether `folded_key` is a
    /// session-ephemeral scratch slot that must stay in memory only.
    pub(crate) fn is_ephemeral(&mut self, folded_key: &str) -> bool {
        self.flush_pending();
        self.is_known_ephemeral(folded_key)
    }
}

#[cfg(test)]
mod tests {
    use super::{EphemeralScratchTracker, parse_numbered_save_slot};

    #[test]
    fn parses_numbered_save_slots_including_digit_ending_game_ids() {
        let ac2 = parse_numbered_save_slot("userdata/amairochocolate2100.sud").unwrap();
        assert_eq!(ac2.prefix, "userdata/amairochocolate");
        assert_eq!(ac2.num, 2100);
        assert_eq!(ac2.ext, "sud");
        assert_eq!(ac2.stem, "userdata/amairochocolate2100");

        let bare = parse_numbered_save_slot("101.sud").unwrap();
        assert_eq!(bare.prefix, "");
        assert_eq!(bare.num, 101);
        assert_eq!(bare.stem, "101");

        // Non-save-slot extensions and non-numeric stems are ignored.
        assert!(parse_numbered_save_slot("bgi.gdb").is_none());
        assert!(parse_numbered_save_slot("bgi0000.cad").is_none());
        assert!(parse_numbered_save_slot("userdata/readme.txt").is_none());
        assert!(parse_numbered_save_slot("userdata/slot.sud").is_none());
        assert!(parse_numbered_save_slot("dir100/slot.sud").is_none());
    }

    #[test]
    fn detects_consecutive_absent_pair_for_digit_ending_game_id_and_preserves_real_slots() {
        let mut tracker = EphemeralScratchTracker::default();
        tracker.observe_delete("userdata/amairochocolate2100.sud", false);
        tracker.observe_delete("userdata/amairochocolate2101.sud", false);

        assert!(tracker.is_ephemeral("userdata/amairochocolate2101.sud"));
        assert!(tracker.is_ephemeral("userdata/amairochocolate2100.sud"));
        // Manual (000), loadable autosave (089..098), and quick save (102..111) stay persistent.
        assert!(!tracker.is_ephemeral("userdata/amairochocolate2000.sud"));
        assert!(!tracker.is_ephemeral("userdata/amairochocolate2089.sud"));
        assert!(!tracker.is_ephemeral("userdata/amairochocolate2098.sud"));
        assert!(!tracker.is_ephemeral("userdata/amairochocolate2102.sud"));
        assert!(!tracker.is_ephemeral("bgi.gdb"));
    }

    #[test]
    fn detects_arbitrary_game_scratch_pairs_without_excluding_manual_slots_100_101() {
        for (game, scratch_a, scratch_b) in [
            ("daitosyokannohitujikai", "150", "151"),
            ("meltymoment", "204", "205"),
            ("sennohatoutsukisomenokouki", "280", "281"),
            ("greengreen", "120", "121"),
        ] {
            let mut tracker = EphemeralScratchTracker::default();
            let path_a = format!("userdata/{game}{scratch_a}.sud");
            let path_b = format!("userdata/{game}{scratch_b}.sud");
            tracker.observe_delete(&path_a, false);
            tracker.observe_delete(&path_b, false);

            assert!(tracker.is_ephemeral(&path_a), "{path_a}");
            assert!(tracker.is_ephemeral(&path_b), "{path_b}");
            // Slots 100/101 remain persistent manual saves in games with >100 manual slots!
            assert!(
                !tracker.is_ephemeral(&format!("userdata/{game}100.sud")),
                "{game} slot 100 must remain persistent"
            );
            assert!(
                !tracker.is_ephemeral(&format!("userdata/{game}101.sud")),
                "{game} slot 101 must remain persistent"
            );
        }
    }

    #[test]
    fn supports_descending_absent_scratch_pair() {
        let mut tracker = EphemeralScratchTracker::default();
        tracker.observe_delete("userdata/itsuka101.sud", false);
        tracker.observe_delete("userdata/itsuka100.sud", false);

        assert!(tracker.is_ephemeral("userdata/itsuka100.sud"));
        assert!(tracker.is_ephemeral("userdata/itsuka101.sud"));
        assert!(!tracker.is_ephemeral("userdata/itsuka102.sud"));
    }

    #[test]
    fn covers_companion_extensions_for_scratch_pair_but_ignores_single_slot_manual_delete() {
        let mut tracker = EphemeralScratchTracker::default();
        // OshiLove startup purges absent 120.sud & 121.sud.
        tracker.observe_delete("userdata/oshilove120.sud", false);
        tracker.observe_delete("userdata/oshilove121.sud", false);

        // Companion .sah/.sad files for the scratch stems are also ephemeral.
        for ext in ["sud", "sah", "sad"] {
            assert!(tracker.is_ephemeral(&format!("userdata/oshilove120.{ext}")));
            assert!(tracker.is_ephemeral(&format!("userdata/oshilove121.{ext}")));
        }

        // Manual deletion of slot 005 (.sud exists, .sah/.sad absent) and slot 006 marks nothing ephemeral.
        for slot in ["005", "006"] {
            tracker.observe_delete(&format!("userdata/oshilove{slot}.sud"), true);
            tracker.observe_delete(&format!("userdata/oshilove{slot}.sah"), false);
            tracker.observe_delete(&format!("userdata/oshilove{slot}.sad"), false);
        }
        for slot in ["005", "006"] {
            for ext in ["sud", "sah", "sad"] {
                assert!(!tracker.is_ephemeral(&format!("userdata/oshilove{slot}.{ext}")));
            }
        }
    }

    #[test]
    fn bulk_delete_sweeps_never_mark_any_slot_ephemeral() {
        // 1. All-absent sweep (slots 0..5).
        let mut all_absent = EphemeralScratchTracker::default();
        for slot in 0..5 {
            all_absent.observe_delete(&format!("userdata/game{slot:03}.sud"), false);
        }
        for slot in 0..5 {
            assert!(!all_absent.is_ephemeral(&format!("userdata/game{slot:03}.sud")));
        }

        // 2. Leading absent pair followed by an existing 3rd slot (slots 10..13).
        let mut trailing_exists = EphemeralScratchTracker::default();
        trailing_exists.observe_delete("userdata/game010.sud", false);
        trailing_exists.observe_delete("userdata/game011.sud", false);
        trailing_exists.observe_delete("userdata/game012.sud", true);
        for slot in 10..=12 {
            assert!(!trailing_exists.is_ephemeral(&format!("userdata/game{slot:03}.sud")));
        }

        // 3. Leading existing slot followed by two absent slots (slots 0..3).
        let mut leading_exists = EphemeralScratchTracker::default();
        leading_exists.observe_delete("userdata/game000.sud", true);
        assert!(!leading_exists.is_known_ephemeral("userdata/game000.sud"));
        leading_exists.observe_delete("userdata/game001.sud", false);
        leading_exists.observe_delete("userdata/game002.sud", false);
        for slot in 0..=2 {
            assert!(!leading_exists.is_ephemeral(&format!("userdata/game{slot:03}.sud")));
        }

        // 4. Descending 4-slot sweep (slots 50..=47).
        let mut desc = EphemeralScratchTracker::default();
        for slot in (47..=50).rev() {
            desc.observe_delete(&format!("userdata/game{slot:03}.sud"), false);
        }
        for slot in 47..=50 {
            assert!(!desc.is_ephemeral(&format!("userdata/game{slot:03}.sud")));
        }
    }

    #[test]
    fn slot_zero_pair_is_never_marked_ephemeral() {
        let mut tracker = EphemeralScratchTracker::default();
        tracker.observe_delete("userdata/game000.sud", false);
        tracker.observe_delete("userdata/game001.sud", false);
        assert!(!tracker.is_ephemeral("userdata/game000.sud"));
        assert!(!tracker.is_ephemeral("userdata/game001.sud"));
    }

    #[test]
    fn known_ephemeral_slots_survive_subsequent_in_session_deletes_and_reboots() {
        let mut tracker = EphemeralScratchTracker::default();
        // Initial boot: both absent.
        tracker.observe_delete("userdata/game100.sud", false);
        tracker.observe_delete("userdata/game101.sud", false);
        assert!(tracker.is_ephemeral("userdata/game101.sud"));

        // After choice + Sys80:E1 reboot: 100 exists in memory, 101 absent.
        tracker.observe_delete("userdata/game100.sud", true);
        assert!(tracker.is_known_ephemeral("userdata/game100.sud"));
        tracker.observe_delete("userdata/game101.sud", false);
        assert!(tracker.is_ephemeral("userdata/game100.sud"));
        assert!(tracker.is_ephemeral("userdata/game101.sud"));
    }
}
