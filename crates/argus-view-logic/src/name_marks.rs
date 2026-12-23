//! Optional marks after a process name, also shown in history and watch.
//! On Apple silicon the architecture mark identifies code running under
//! Rosetta. The shield distinguishes third-party processes running as root.
//!
//! Each mark can be turned off in the settings, and all are on by default.
//! A process is marked only from what was read of it: one whose facts are
//! not known (yet) carries no mark.

use crate::model::Row;
use crate::prefs::Prefs;
use argus_core::ProcessRow;
use argus_core::signatures::State;

/// The architecture mark: translated x86-64 on Apple silicon, 32-bit on Windows.
pub const X86: &str = "nameMarks.x86";

/// The preference that marks programs run as administrator (`bool`, on by
/// default).
pub const ELEVATED: &str = "nameMarks.elevated";

/// The preference that marks programs that are not signed or whose signature
/// does not verify (`bool`, on by default). It also has the programs checked
/// in the background.
pub const SIGNATURE: &str = "nameMarks.signature";

/// The marks shown, as the settings choose them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    pub signature: bool,
    pub x86: bool,
    pub elevated: bool,
}

impl Default for Shown {
    fn default() -> Self {
        Self {
            signature: true,
            x86: true,
            elevated: true,
        }
    }
}

impl Shown {
    /// The marks the preferences show.
    pub fn load(prefs: &Prefs) -> Self {
        let all = Self::default();
        Self {
            signature: prefs.get(SIGNATURE, all.signature),
            x86: prefs.get(X86, all.x86),
            elevated: prefs.get(ELEVATED, all.elevated),
        }
    }
}

/// macOS reports the running architecture, including for universal binaries.
pub fn x86(process: &ProcessRow) -> bool {
    if cfg!(target_os = "macos") {
        process.facts.architecture == Some("x64")
    } else {
        matches!(process.facts.architecture, Some("x86" | "arm"))
    }
}

/// A third-party program running as root on macOS (always session zero),
/// or elevated in a user's session on Windows.
pub fn elevated(process: &ProcessRow) -> bool {
    process.facts.elevated == Some(true)
        && !process.windows_process
        && (cfg!(target_os = "macos") || process.session_id != 0)
}

/// Runs a program whose file carries a signature that does not verify.
pub fn invalid(process: &ProcessRow) -> bool {
    process
        .signature
        .as_deref()
        .is_some_and(|signature| signature.state.invalid())
}

/// Runs a program whose file has no signature. Unknown while it is being
/// checked, and when it could not be.
pub fn unsigned(process: &ProcessRow) -> bool {
    process
        .signature
        .as_deref()
        .is_some_and(|signature| signature.state == State::Unsigned)
}

/// How many of a row's processes carry each mark: a group is marked when
/// one of them is, its hint says how many.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Processes whose program's signature does not verify.
    pub invalid: usize,
    pub x86: usize,
    pub elevated: usize,
    /// Processes whose program is not signed.
    pub unsigned: usize,
}

impl Counts {
    /// Count a process once, irrespective of how many windows it owns.
    pub fn of<'a>(members: impl IntoIterator<Item = &'a ProcessRow>) -> Self {
        let mut counts = Self::default();
        for process in members {
            counts.invalid += usize::from(invalid(process));
            counts.unsigned += usize::from(unsigned(process));
            counts.x86 += usize::from(x86(process));
            counts.elevated += usize::from(elevated(process));
        }
        counts
    }

    pub fn of_row(row: &Row) -> Self {
        Self::of(row.members())
    }

    /// The counts of the marks `shown`, the others none.
    pub fn shown(self, shown: Shown) -> Self {
        Self {
            invalid: if shown.signature { self.invalid } else { 0 },
            unsigned: if shown.signature { self.unsigned } else { 0 },
            x86: if shown.x86 { self.x86 } else { 0 },
            elevated: if shown.elevated { self.elevated } else { 0 },
        }
    }

    pub fn is_empty(self) -> bool {
        self == Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::{Counts, Shown, elevated, invalid, unsigned, x86};
    use argus_core::ProcessRow;
    use argus_core::signatures::{Signature, State};
    use std::sync::Arc;

    fn process(architecture: Option<&'static str>, elevated: Option<bool>) -> ProcessRow {
        let mut process = ProcessRow {
            session_id: 1,
            ..Default::default()
        };
        process.facts.architecture = architecture;
        process.facts.elevated = elevated;
        process
    }

    #[test]
    fn architecture_mark_matches_the_platform() {
        assert_eq!(x86(&process(Some("x86"), None)), !cfg!(target_os = "macos"));
        assert_eq!(x86(&process(Some("arm"), None)), !cfg!(target_os = "macos"));
        assert_eq!(x86(&process(Some("x64"), None)), cfg!(target_os = "macos"));
        assert!(!x86(&process(Some("arm64"), None)));
        assert!(!x86(&process(None, None)));
    }

    #[test]
    fn a_privileged_third_party_process_has_a_shield() {
        assert!(elevated(&process(None, Some(true))));
        assert!(!elevated(&process(None, Some(false))));
        assert!(!elevated(&process(None, None)));
        let service = ProcessRow {
            session_id: 0,
            ..process(None, Some(true))
        };
        assert_eq!(elevated(&service), cfg!(target_os = "macos"));
        let windows = ProcessRow {
            windows_process: true,
            ..process(None, Some(true))
        };
        assert!(!elevated(&windows));
    }

    #[test]
    fn counts_cover_every_member_and_drop_the_marks_turned_off() {
        let marked = if cfg!(target_os = "macos") {
            "x64"
        } else {
            "x86"
        };
        let members = [
            process(Some(marked), Some(true)),
            process(Some(marked), Some(false)),
            process(Some("arm64"), Some(true)),
            process(None, None),
        ];
        let counts = Counts::of(&members);
        assert_eq!(
            counts,
            Counts {
                x86: 2,
                elevated: 2,
                ..Counts::default()
            }
        );
        assert!(!counts.is_empty());
        let hidden = counts.shown(Shown {
            x86: false,
            ..Shown::default()
        });
        assert_eq!(
            hidden,
            Counts {
                elevated: 2,
                ..Counts::default()
            }
        );
        assert!(
            counts
                .shown(Shown {
                    x86: false,
                    elevated: false,
                    ..Shown::default()
                })
                .is_empty()
        );
        assert!(Counts::of(&[]).is_empty());
    }

    #[test]
    fn the_signature_marks_go_by_what_the_check_told() {
        let signed = |state| ProcessRow {
            signature: Some(Arc::new(Signature::unnamed(state))),
            ..Default::default()
        };
        let members = [
            signed(State::Unsigned),
            signed(State::Unsigned),
            signed(State::Modified),
            signed(State::Expired),
            signed(State::Embedded),
            signed(State::Package),
            // Neither known to hold nor known not to, and not checked yet.
            signed(State::Unconfirmed),
            signed(State::Unknown),
            ProcessRow::default(),
        ];
        assert!(unsigned(&members[0]) && !invalid(&members[0]));
        assert!(invalid(&members[2]) && !unsigned(&members[2]));
        let counts = Counts::of(&members);
        assert_eq!((counts.unsigned, counts.invalid), (2, 2));
        let off = counts.shown(Shown {
            signature: false,
            ..Shown::default()
        });
        assert!(off.is_empty(), "one switch for both");
    }

    #[test]
    fn every_mark_is_shown_by_default() {
        assert_eq!(
            Shown::default(),
            Shown {
                signature: true,
                x86: true,
                elevated: true
            }
        );
    }
}
