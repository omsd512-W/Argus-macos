//! Rules that give programs a priority or efficiency mode as they start: the
//! engine checks every new process instance against the rules once, and every
//! running one again whenever the rules change.

mod worker;
pub use worker::{RuleExecutor, RuleWorker};

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

use serde::{Deserialize, Serialize};

#[cfg(any(windows, target_os = "macos"))]
use crate::actions;
use crate::actions::{ActionError, Priority};
use crate::identity::ProcessBirthMs;
#[cfg(windows)]
use crate::process::ProcessRow;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessRule {
    pub id: String,
    /// Executable file name, matched case-insensitively (`chrome.exe`).
    pub name: String,
    pub enabled: bool,
    pub priority: Option<Priority>,
    /// `Some(true)` turns efficiency mode on, `Some(false)` off.
    pub efficiency: Option<bool>,
}

impl ProcessRule {
    fn active(&self) -> bool {
        self.enabled && (self.priority.is_some() || self.efficiency.is_some())
    }
}

/// What a rule has done since Argus started (or since it was last edited).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RuleStats {
    pub applied: u32,
    /// Processes of which it changed the efficiency mode but not the priority
    /// it was to set too, and the other way round (`RuleOutcome`).
    pub efficiency_only: u32,
    pub priority_only: u32,
    /// Processes it could not change without administrator rights.
    pub denied: u32,
    /// Transport or other unexpected errors; never silently replayed.
    pub failed: u32,
}

/// What became of a rule on one process.
#[derive(Debug, Clone, PartialEq)]
pub enum RuleOutcome {
    /// Of all it was to change.
    Whole(Result<(), ActionError>),
    /// One of the two changed, and stays so; the other was refused.
    EfficiencyOnly,
    PriorityOnly,
}

/// A process to check the rules against.
#[derive(Debug, Clone, Copy)]
pub struct Candidate<'a> {
    pub pid: u32,
    pub created: ProcessBirthMs,
    pub name: &'a str,
    /// The number of the program it runs (`mac_proc::process_version`): on
    /// macOS a process can become another program, be it one of the same name,
    /// and stay the same instance.
    pub program: Option<i32>,
}

/// A process instance and what it ran when it was checked.
type Checked = (u32, ProcessBirthMs, u64);

fn checked(process: &Candidate) -> Checked {
    let mut hasher = DefaultHasher::new();
    (process.name, process.program).hash(&mut hasher);
    (process.pid, process.created, hasher.finish())
}

#[derive(Default)]
pub struct RuleEngine {
    rules: Vec<ProcessRule>,
    /// Active rule (index into `rules`) by lowercase executable name.
    by_name: HashMap<String, usize>,
    /// Process instances already checked.
    seen: HashSet<Checked>,
    scratch_seen: HashSet<Checked>,
    stats: HashMap<String, RuleStats>,
    /// Check every process on the next call, not just new ones.
    recheck: bool,
}

impl RuleEngine {
    pub fn set_rules(&mut self, rules: Vec<ProcessRule>) {
        self.by_name.clear();
        for (i, r) in rules.iter().enumerate() {
            if r.active() {
                // The first rule for a name wins.
                self.by_name
                    .entry(r.name.trim().to_lowercase())
                    .or_insert(i);
            }
        }
        // An edited rule starts counting again.
        let old: HashMap<&str, &ProcessRule> =
            self.rules.iter().map(|r| (r.id.as_str(), r)).collect();
        self.stats.retain(|id, _| {
            rules.iter().any(|r| {
                &r.id == id
                    && old.get(id.as_str()).is_some_and(|o| {
                        o.name == r.name
                            && o.enabled == r.enabled
                            && o.priority == r.priority
                            && o.efficiency == r.efficiency
                    })
            })
        });
        self.rules = rules;
        self.recheck = true;
    }

    /// Applies the rules to processes that started since the last call (to all
    /// of them right after the rules changed).
    #[cfg(windows)]
    pub fn apply(&mut self, processes: &[ProcessRow]) {
        self.apply_with(
            processes
                .iter()
                .map(|p| (p.pid, p.create_time, p.name.as_ref())),
            apply_rule,
        );
    }

    /// The host can execute matched rules outside the sampling thread and
    /// route them through a privileged service without changing matching.
    pub fn apply_with<'a>(
        &mut self,
        processes: impl IntoIterator<Item = (u32, ProcessBirthMs, &'a str)>,
        mut execute: impl FnMut(&ProcessRule, u32, ProcessBirthMs) -> Result<(), ActionError>,
    ) {
        let processes = processes.into_iter().map(|(pid, created, name)| Candidate {
            pid,
            created,
            name,
            program: None,
        });
        self.apply_parts_with(processes, |rule, process| {
            RuleOutcome::Whole(execute(rule, process.pid, process.created))
        });
    }

    /// The same, where a rule may change one thing of a process though the
    /// other is refused.
    pub fn apply_parts_with<'a>(
        &mut self,
        processes: impl IntoIterator<Item = Candidate<'a>>,
        mut execute: impl FnMut(&ProcessRule, &Candidate<'a>) -> RuleOutcome,
    ) {
        if self.by_name.is_empty() {
            // Nothing to do; adding a rule rechecks everything anyway.
            self.seen.clear();
            if self.seen.capacity() > 64 {
                self.seen.shrink_to_fit();
            }
            self.scratch_seen.clear();
            if self.scratch_seen.capacity() > 64 {
                self.scratch_seen.shrink_to_fit();
            }
            self.recheck = false;
            return;
        }
        let processes = processes.into_iter();
        self.scratch_seen.clear();
        self.scratch_seen.reserve(processes.size_hint().0);
        let mut name = String::new();
        for process in processes {
            let process_name = process.name;
            let key = checked(&process);
            self.scratch_seen.insert(key);
            if !self.recheck && self.seen.contains(&key) {
                continue;
            }
            name.clear();
            if process_name.is_ascii() {
                name.push_str(process_name);
                name.make_ascii_lowercase();
            } else {
                // Match the full-string mapping used for stored rules, including
                // context-sensitive letters such as Greek final sigma.
                name = process_name.to_lowercase();
            }
            let Some(&i) = self.by_name.get(&name) else {
                continue;
            };
            let rule = &self.rules[i];
            let result = execute(rule, &process);
            let stats = self.stats.entry(rule.id.clone()).or_default();
            match result {
                RuleOutcome::Whole(Ok(())) => stats.applied += 1,
                RuleOutcome::EfficiencyOnly => stats.efficiency_only += 1,
                RuleOutcome::PriorityOnly => stats.priority_only += 1,
                RuleOutcome::Whole(Err(ActionError::AccessDenied)) => stats.denied += 1,
                RuleOutcome::Whole(Err(ActionError::NotFound)) => {}
                RuleOutcome::Whole(Err(_)) => stats.failed += 1,
            }
        }
        std::mem::swap(&mut self.seen, &mut self.scratch_seen);
        self.scratch_seen.clear();
        let reserve = self.seen.len() + 32;
        if self.seen.capacity() > reserve * 2 {
            self.seen.shrink_to(reserve);
        }
        if self.scratch_seen.capacity() > reserve * 2 {
            self.scratch_seen.shrink_to(reserve);
        }
        self.recheck = false;
    }

    pub fn stats(&self) -> HashMap<String, RuleStats> {
        self.stats.clone()
    }

    /// A different executor (service started/stopped/restarted) starts a fresh
    /// accounting period and retries processes denied under the old rights.
    pub fn reset_executor(&mut self) {
        self.stats.clear();
        self.recheck = true;
    }
}

#[cfg(any(windows, target_os = "macos"))]
pub fn apply_rule(
    rule: &ProcessRule,
    pid: u32,
    create_time: ProcessBirthMs,
) -> Result<(), ActionError> {
    // Efficiency mode first: turning it on also lowers the priority, which an
    // explicit priority in the same rule then overrides.
    if let Some(on) = rule.efficiency {
        actions::set_efficiency_mode(pid, create_time, on)?;
    }
    if let Some(priority) = rule.priority {
        actions::set_priority(pid, create_time, priority)?;
    }
    Ok(())
}

/// Each change by itself, and what came of both: macOS refuses to raise a
/// priority, but not the efficiency mode the same rule turns on.
#[cfg(target_os = "macos")]
pub fn apply_parts(
    rule: &ProcessRule,
    process: &Candidate,
    current: &dyn Fn() -> bool,
) -> RuleOutcome {
    let (pid, create_time) = (process.pid, process.created);
    // It became another program since it was sampled, which has the rules for
    // that one to come.
    let replaced =
        || process.program.is_some() && crate::mac_proc::process_version(pid) != process.program;
    if replaced() {
        return RuleOutcome::Whole(Err(ActionError::NotFound));
    }
    let efficiency = rule
        .efficiency
        .map(|on| actions::set_efficiency_mode(pid, create_time, on));
    // Priority is a separate system call. The rule may have been disabled
    // or the program replaced during the efficiency change.
    if efficiency.is_some() && rule.priority.is_some() && (!current() || replaced()) {
        return RuleOutcome::Whole(Err(ActionError::NotFound));
    }
    let priority = rule
        .priority
        .map(|priority| actions::set_priority(pid, create_time, priority).map(drop));
    joined(efficiency, priority)
}

#[cfg(any(target_os = "macos", test))]
fn joined(
    efficiency: Option<Result<(), ActionError>>,
    priority: Option<Result<(), ActionError>>,
) -> RuleOutcome {
    match (efficiency, priority) {
        // Nothing is left of a process that ended in between.
        (Some(Err(ActionError::NotFound)), _) | (_, Some(Err(ActionError::NotFound))) => {
            RuleOutcome::Whole(Err(ActionError::NotFound))
        }
        (Some(Ok(())), Some(Err(_))) => RuleOutcome::EfficiencyOnly,
        (Some(Err(_)), Some(Ok(()))) => RuleOutcome::PriorityOnly,
        (Some(result), _) | (None, Some(result)) => RuleOutcome::Whole(result),
        (None, None) => RuleOutcome::Whole(Ok(())),
    }
}

#[cfg(test)]
mod tests {
    use super::{Candidate, ProcessRule, RuleEngine, RuleOutcome, RuleStats, joined};
    use crate::ProcessBirthMs;
    use crate::actions::{ActionError, Priority};

    fn rule(id: &str, name: &str) -> ProcessRule {
        ProcessRule {
            id: id.into(),
            name: name.into(),
            enabled: true,
            priority: Some(Priority::High),
            efficiency: Some(true),
        }
    }

    #[test]
    fn what_took_effect_is_told_where_the_rest_was_refused() {
        let denied = || Err(ActionError::AccessDenied);
        let gone = || Err(ActionError::NotFound);
        for (efficiency, priority, expected) in [
            (Some(Ok(())), Some(Ok(())), RuleOutcome::Whole(Ok(()))),
            (Some(Ok(())), Some(denied()), RuleOutcome::EfficiencyOnly),
            (Some(denied()), Some(Ok(())), RuleOutcome::PriorityOnly),
            (Some(denied()), Some(denied()), RuleOutcome::Whole(denied())),
            (None, Some(denied()), RuleOutcome::Whole(denied())),
            (Some(Ok(())), None, RuleOutcome::Whole(Ok(()))),
            (Some(Ok(())), Some(gone()), RuleOutcome::Whole(gone())),
        ] {
            assert_eq!(joined(efficiency, priority), expected);
        }
        let mut engine = RuleEngine::default();
        engine.set_rules(vec![rule("r", "worker")]);
        let outcomes = [
            RuleOutcome::EfficiencyOnly,
            RuleOutcome::Whole(denied()),
            RuleOutcome::PriorityOnly,
            RuleOutcome::EfficiencyOnly,
            RuleOutcome::Whole(Ok(())),
            RuleOutcome::Whole(gone()),
        ];
        let processes = (0..6).map(|pid| Candidate {
            pid,
            created: ProcessBirthMs::from_raw(1),
            name: "worker",
            program: None,
        });
        engine.apply_parts_with(processes, |_, process| {
            outcomes[process.pid as usize].clone()
        });
        assert_eq!(
            engine.stats()["r"],
            RuleStats {
                applied: 1,
                efficiency_only: 2,
                priority_only: 1,
                denied: 1,
                failed: 0,
            }
        );
    }

    #[test]
    fn a_process_that_becomes_another_program_is_checked_again() {
        let mut engine = RuleEngine::default();
        engine.set_rules(vec![rule("shell", "sh"), rule("worker", "worker")]);
        let mut applied = Vec::new();
        // Started by a script, which then becomes the program.
        for name in ["launcher", "launcher", "worker", "worker", "sh"] {
            engine.apply_with([(7, ProcessBirthMs::from_raw(1), name)], |rule, pid, _| {
                applied.push((rule.id.clone(), pid));
                Ok(())
            });
        }
        assert_eq!(applied, [("worker".into(), 7), ("shell".into(), 7)]);
    }

    #[test]
    fn a_program_of_the_same_name_is_checked_once_too() {
        let mut engine = RuleEngine::default();
        engine.set_rules(vec![rule("worker", "worker")]);
        let mut applied = Vec::new();
        // The third takes over from the second under the name that had.
        for (name, program) in [
            ("launcher", 4),
            ("worker", 5),
            ("worker", 5),
            ("worker", 6),
            ("worker", 6),
            ("launcher", 7),
            ("worker", 8),
        ] {
            let process = Candidate {
                pid: 7,
                created: ProcessBirthMs::from_raw(1),
                name,
                program: Some(program),
            };
            engine.apply_parts_with([process], |_, process| {
                applied.push(process.program);
                RuleOutcome::Whole(Ok(()))
            });
        }
        assert_eq!(applied, [Some(5), Some(6), Some(8)]);
    }

    #[test]
    fn unicode_case_variants_match_stored_rules_once_per_process() {
        for (saved, running) in [
            ("EDITOR.EXE", "editor.exe"),
            ("РЕДАКТОР.EXE", "Редактор.exe"),
            ("ÉDITEUR.EXE", "éditeur.exe"),
            ("ΟΣ-1.EXE", "ος-1.exe"),
        ] {
            let mut engine = RuleEngine::default();
            engine.set_rules(vec![ProcessRule {
                id: "rule".into(),
                name: saved.into(),
                enabled: true,
                priority: None,
                efficiency: Some(true),
            }]);
            let mut applied = Vec::new();
            for _ in 0..2 {
                engine.apply_with(
                    [
                        (1, ProcessBirthMs::from_raw(1), saved),
                        (2, ProcessBirthMs::from_raw(2), running),
                        (3, ProcessBirthMs::from_raw(3), "unrelated.exe"),
                    ],
                    |_, pid, _| {
                        applied.push(pid);
                        Ok(())
                    },
                );
            }
            assert_eq!(applied, [1, 2], "{saved} / {running}");
            assert_eq!(engine.stats()["rule"].applied, 2);
        }
    }
}
