//! Applies the rules for processes as they start, on a thread of its own: the
//! counterpart of the Windows client's runner without the privileged service,
//! so that they reach the user's own processes.
use std::{
    collections::HashMap,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread::JoinHandle,
};

use argus_core::{
    ProcessBirthMs, ProcessRow,
    rules::{self, Candidate, ProcessRule, RuleEngine, RuleStats},
};

struct Target {
    pid: u32,
    created: ProcessBirthMs,
    name: Arc<str>,
    program: Option<i32>,
}

#[derive(Default)]
struct Control {
    /// Rules not taken over yet.
    rules: Option<Vec<ProcessRule>>,
    /// Whether any rule does something: nothing is compared otherwise.
    active: bool,
    /// No sample was taken over for a while: the last one is of no use.
    outdated: bool,
    /// The last sample; a newer one replaces one not looked at yet.
    targets: Option<Vec<Target>>,
    stats: HashMap<String, RuleStats>,
    stop: bool,
}

#[derive(Default)]
struct Shared {
    control: Mutex<Control>,
    changed: Condvar,
}

impl Shared {
    fn control(&self) -> MutexGuard<'_, Control> {
        self.control.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct RuleRunner {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl RuleRunner {
    pub fn spawn(_elevated: bool) -> Self {
        let shared = Arc::<Shared>::default();
        let worker = shared.clone();
        let thread = std::thread::Builder::new()
            .name("argus-rules".into())
            .spawn(move || run(&worker))
            .ok();
        Self { shared, thread }
    }

    pub fn inactive() -> Self {
        Self {
            shared: Arc::default(),
            thread: None,
        }
    }

    /// Takes over the rules, for the processes of the last sample too.
    pub fn set_rules(&self, rules: Vec<ProcessRule>) {
        let mut control = self.shared.control();
        control.outdated |= !control.active;
        control.active = rules
            .iter()
            .any(|rule| rule.enabled && (rule.priority.is_some() || rule.efficiency.is_some()));
        control.rules = Some(rules);
        control.stats.clear();
        self.shared.changed.notify_one();
    }

    pub fn stats(&self) -> HashMap<String, RuleStats> {
        self.shared.control().stats.clone()
    }

    pub fn observe(&self, processes: &[ProcessRow]) {
        if self.thread.is_none() || !self.shared.control().active {
            return;
        }
        let targets = processes
            .iter()
            .filter(|process| process.create_time.is_known())
            .map(|process| Target {
                pid: process.pid,
                created: process.create_time,
                name: process.name.clone(),
                program: process.sampled.program,
            })
            .collect();
        self.shared.control().targets = Some(targets);
        self.shared.changed.notify_one();
    }
}

impl Drop for RuleRunner {
    fn drop(&mut self) {
        self.shared.control().stop = true;
        self.shared.changed.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(shared: &Shared) {
    let mut engine = RuleEngine::default();
    let mut targets = Vec::new();
    loop {
        {
            let mut control = shared.control();
            while !control.stop && control.rules.is_none() && control.targets.is_none() {
                control = shared
                    .changed
                    .wait(control)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if control.stop {
                return;
            }
            if let Some(rules) = control.rules.take() {
                engine.set_rules(rules);
                engine.reset_executor();
            }
            if std::mem::take(&mut control.outdated) {
                targets.clear();
            }
            if let Some(sample) = control.targets.take() {
                targets = sample;
            }
        }
        engine.apply_parts_with(
            targets.iter().map(|target| Candidate {
                pid: target.pid,
                created: target.created,
                name: &target.name,
                program: target.program,
            }),
            rules::apply_parts,
        );
        let mut control = shared.control();
        // Counts of rules replaced meanwhile are of no use.
        if control.rules.is_none() {
            control.stats = engine.stats();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };

    use argus_core::{
        mac_proc::{process_identity, process_version},
        process::Sampled,
    };

    use super::*;

    struct Asleep(Child);

    impl Drop for Asleep {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn rule(efficiency: Option<bool>) -> ProcessRule {
        ProcessRule {
            id: "test".into(),
            name: "SLEEP".into(),
            enabled: true,
            priority: None,
            efficiency,
        }
    }

    fn applied(runner: &RuleRunner) -> u64 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let applied = runner.stats().get("test").map_or(0, |stats| stats.applied);
            if applied > 0 || Instant::now() > deadline {
                return applied.into();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_rule_reaches_a_process_of_its_name_once() {
        let child = Asleep(Command::new("/bin/sleep").arg("30").spawn().unwrap());
        let identity = argus_core::mac_proc::process_identity(child.0.id()).unwrap();
        let row = ProcessRow {
            pid: child.0.id(),
            create_time: identity.birth_ms.into(),
            name: "sleep".into(),
            ..ProcessRow::default()
        };
        let runner = RuleRunner::spawn(false);
        runner.set_rules(vec![rule(Some(true))]);
        runner.observe(std::slice::from_ref(&row));
        assert_eq!(applied(&runner), 1);
        runner.observe(std::slice::from_ref(&row));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(applied(&runner), 1, "each process is changed once");
    }

    /// The number of the program `pid` runs, once it is another than `before`
    /// and stays: `/bin/sh` becomes the shell that stands for it as it starts.
    fn next_program(pid: u32, before: Option<i32>) -> Option<i32> {
        let until = Instant::now() + Duration::from_secs(10);
        let (mut last, mut since) = (before, Instant::now());
        while Instant::now() < until {
            let now = process_version(pid);
            if now != last {
                (last, since) = (now, Instant::now());
            } else if last != before && since.elapsed() > Duration::from_millis(200) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        last
    }

    #[test]
    fn a_program_that_takes_over_under_the_same_name_has_the_rule_too() {
        let mut child = Asleep(
            Command::new("/bin/sh")
                .args(["-c", "read x; exec /bin/sh -c 'read x'"])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        let mut input = child.0.stdin.take().unwrap();
        let first = next_program(pid, None);
        let row = |program| ProcessRow {
            pid,
            create_time: process_identity(pid).unwrap().birth_ms.into(),
            name: "sleep".into(),
            sampled: Sampled {
                program,
                ..Sampled::default()
            },
            ..ProcessRow::default()
        };
        let runner = RuleRunner::spawn(false);
        runner.set_rules(vec![rule(Some(true))]);
        let observe = |row: &ProcessRow| {
            for _ in 0..2 {
                runner.observe(std::slice::from_ref(row));
                std::thread::sleep(Duration::from_millis(50));
            }
            applied(&runner)
        };
        let before = row(first);
        assert_eq!(observe(&before), 1);
        input.write_all(b"\n").unwrap();
        let second = next_program(pid, first);
        assert_ne!(first, second);
        // Sampled before it took over: that program is there no more.
        runner.set_rules(vec![rule(Some(true))]);
        runner.observe(std::slice::from_ref(&before));
        std::thread::sleep(Duration::from_millis(50));
        assert!(runner.stats().get("test").is_none_or(|s| s.applied == 0));
        assert_eq!(observe(&row(second)), 1);
    }

    #[test]
    fn rules_turned_on_again_wait_for_the_next_sample() {
        let child = Asleep(Command::new("/bin/sleep").arg("30").spawn().unwrap());
        let identity = argus_core::mac_proc::process_identity(child.0.id()).unwrap();
        let row = ProcessRow {
            pid: child.0.id(),
            create_time: identity.birth_ms.into(),
            name: "sleep".into(),
            ..ProcessRow::default()
        };
        let runner = RuleRunner::spawn(false);
        runner.set_rules(vec![rule(Some(true))]);
        runner.observe(std::slice::from_ref(&row));
        assert_eq!(applied(&runner), 1);
        // A change takes the last sample, which is as good as new.
        runner.set_rules(vec![rule(Some(false))]);
        assert_eq!(applied(&runner), 1);
        // One after nothing was compared does not.
        runner.set_rules(Vec::new());
        runner.set_rules(vec![rule(Some(true))]);
        std::thread::sleep(Duration::from_millis(100));
        assert!(runner.stats().is_empty() || runner.stats()["test"].applied == 0);
        runner.observe(std::slice::from_ref(&row));
        assert_eq!(applied(&runner), 1);
    }

    #[test]
    fn a_rule_tells_what_took_effect_where_the_rest_takes_root() {
        use argus_core::actions::{Priority, set_priority};
        let child = Asleep(Command::new("/bin/sleep").arg("30").spawn().unwrap());
        let now = || argus_core::mac_proc::process_identity(child.0.id()).unwrap();
        if now().uid == 0 {
            return;
        }
        // Whatever this runs at itself, the rule asks for more than that.
        let created = now().birth_ms.into();
        set_priority(child.0.id(), created, Priority::BelowNormal).unwrap();
        let identity = now();
        let row = ProcessRow {
            pid: child.0.id(),
            create_time: identity.birth_ms.into(),
            name: "sleep".into(),
            ..ProcessRow::default()
        };
        let runner = RuleRunner::spawn(false);
        runner.set_rules(vec![ProcessRule {
            priority: Some(Priority::High),
            ..rule(Some(true))
        }]);
        runner.observe(std::slice::from_ref(&row));
        let deadline = Instant::now() + Duration::from_secs(5);
        while runner.stats().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let expected = RuleStats {
            efficiency_only: 1,
            ..RuleStats::default()
        };
        assert_eq!(runner.stats()["test"], expected);
        assert_eq!(now().nice, identity.nice);
    }

    #[test]
    fn rules_that_do_nothing_compare_nothing() {
        let runner = RuleRunner::spawn(false);
        runner.set_rules(vec![rule(None)]);
        runner.observe(&[ProcessRow::default()]);
        assert!(runner.shared.control().targets.is_none());
    }
}
