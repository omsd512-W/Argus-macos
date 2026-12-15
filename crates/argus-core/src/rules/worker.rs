//! One replaceable process list, one worker. The sampler never waits for an
//! operation. Each rule edit invalidates the batch currently being executed.
use std::{
    collections::HashMap,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread::JoinHandle,
};

use super::{Candidate, ProcessRule, RuleEngine, RuleOutcome, RuleStats};
use crate::{ProcessBirthMs, ProcessRow, actions::ActionError};

/// System-specific execution, including the Windows service's identity.
pub trait RuleExecutor: Send + 'static {
    fn refresh(&mut self) -> u64 {
        0
    }
    /// The worker checks before dispatch. An executor issuing separate
    /// operations must check again between calls, outside the system call.
    fn execute(
        &mut self,
        rule: &ProcessRule,
        target: &Candidate<'_>,
        current: &dyn Fn() -> bool,
    ) -> RuleOutcome;
}

struct Target {
    pid: u32,
    created: ProcessBirthMs,
    program: Option<i32>,
    name: Arc<str>,
}

#[derive(Default)]
struct Control {
    generation: u64,
    rules: Option<Vec<ProcessRule>>,
    active: bool,
    /// Kept across edits while enabled. Disabling drops even an unread list.
    targets: Arc<[Target]>,
    pending: bool,
    stats: HashMap<String, RuleStats>,
    stop: bool,
}

#[derive(Default)]
struct Shared {
    control: Mutex<Control>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Control> {
        self.control.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self, mut executor: impl RuleExecutor) {
        let mut engine = RuleEngine::default();
        let mut previous = None;
        loop {
            let (generation, rules, targets) = {
                let mut c = self
                    .changed
                    .wait_while(self.lock(), |c| !c.stop && !c.pending)
                    .unwrap_or_else(PoisonError::into_inner);
                if c.stop {
                    return;
                }
                c.pending = false;
                (c.generation, c.rules.take(), c.targets.clone())
            };
            if let Some(rules) = rules {
                engine.set_rules(rules);
                engine.reset_executor();
            }
            if !targets.is_empty() {
                let identity = executor.refresh();
                if previous.replace(identity) != Some(identity) {
                    engine.reset_executor();
                }
            }
            engine.apply_parts_with(
                targets.iter().map(|t| Candidate {
                    pid: t.pid,
                    created: t.created,
                    name: &t.name,
                    program: t.program,
                }),
                |rule, process| {
                    let current = || {
                        let c = self.lock();
                        !c.stop && c.generation == generation
                    };
                    if current() {
                        executor.execute(rule, process, &current)
                    } else {
                        RuleOutcome::Whole(Err(ActionError::NotFound))
                    }
                },
            );
            let mut c = self.lock();
            if c.generation == generation {
                c.stats = engine.stats();
            }
        }
    }
}

#[derive(Default)]
pub struct RuleWorker {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl RuleWorker {
    pub fn start(executor: impl RuleExecutor) -> std::io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let worker = shared.clone();
        let thread = std::thread::Builder::new()
            .name("argus-rules".into())
            .spawn(move || worker.run(executor))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    pub fn set_rules(&self, rules: Vec<ProcessRule>) {
        let mut c = self.shared.lock();
        c.generation = c.generation.wrapping_add(1);
        c.active = rules.iter().any(ProcessRule::active);
        if !c.active {
            c.targets = Arc::default();
        }
        c.rules = Some(rules);
        c.stats.clear();
        c.pending = true;
        self.shared.changed.notify_one();
    }

    pub fn stats(&self) -> HashMap<String, RuleStats> {
        self.shared.lock().stats.clone()
    }

    pub fn observe(&self, processes: &[ProcessRow]) {
        if self.thread.is_none() {
            return;
        }
        let generation = {
            let c = self.shared.lock();
            if !c.active {
                return;
            }
            c.generation
        };
        // A disable/re-enable may race the copy, even if both ends are active.
        let targets = processes
            .iter()
            .filter(|p| p.create_time.is_known())
            .map(|p| Target {
                pid: p.pid,
                created: p.create_time,
                name: p.name.clone(),
                program: p.sampled.program,
            })
            .collect();
        self.publish(generation, targets);
    }

    fn publish(&self, generation: u64, targets: Arc<[Target]>) {
        let mut c = self.shared.lock();
        if c.generation == generation && c.active && !c.stop {
            c.targets = targets;
            c.pending = true;
            self.shared.changed.notify_one();
        }
    }
}

impl Drop for RuleWorker {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.shared.lock().stop = true;
            self.shared.changed.notify_one();
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::Priority;
    use std::{
        sync::{
            atomic::{AtomicU64, Ordering},
            mpsc,
        },
        time::{Duration, Instant},
    };

    fn rule(id: &str) -> ProcessRule {
        ProcessRule {
            id: id.into(),
            name: "example.exe".into(),
            enabled: true,
            priority: Some(Priority::Idle),
            efficiency: None,
        }
    }

    fn target(pid: u32) -> ProcessRow {
        ProcessRow {
            pid,
            create_time: ProcessBirthMs::from_raw(10),
            name: "EXAMPLE.EXE".into(),
            ..Default::default()
        }
    }

    fn wait_for(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "worker did not finish");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    struct FakeExecutor {
        backend: Arc<AtomicU64>,
        calls: mpsc::Sender<(String, u32)>,
        gate: Option<mpsc::Receiver<()>>,
    }
    impl RuleExecutor for FakeExecutor {
        fn refresh(&mut self) -> u64 {
            self.backend.load(Ordering::Relaxed)
        }
        fn execute(
            &mut self,
            rule: &ProcessRule,
            target: &Candidate<'_>,
            _current: &dyn Fn() -> bool,
        ) -> RuleOutcome {
            self.calls.send((rule.id.clone(), target.pid)).unwrap();
            if let Some(gate) = self.gate.take() {
                gate.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            RuleOutcome::Whole(if self.backend.load(Ordering::Relaxed) == 0 {
                Err(ActionError::AccessDenied)
            } else {
                Ok(())
            })
        }
    }

    #[test]
    fn slow_rule_never_locks_settings_and_obsolete_samples_are_replaced() {
        let (tx, calls) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let runner = Arc::new(
            RuleWorker::start(FakeExecutor {
                backend: Arc::new(AtomicU64::new(1)),
                calls: tx,
                gate: Some(gate),
            })
            .unwrap(),
        );
        runner.set_rules(vec![rule("old")]);
        runner.observe(&[target(101), target(102)]);
        assert_eq!(
            calls.recv_timeout(Duration::from_secs(5)).unwrap(),
            ("old".into(), 101)
        );
        let (done, changed) = mpsc::channel();
        let setter = {
            let runner = runner.clone();
            std::thread::spawn(move || {
                runner.observe(&[target(203)]);
                runner.observe(&[target(204)]);
                runner.set_rules(vec![rule("new")]);
                assert!(runner.stats().is_empty());
                done.send(()).unwrap();
            })
        };
        let responsive = changed.recv_timeout(Duration::from_secs(2)).is_ok();
        release.send(()).unwrap();
        assert!(responsive, "settings waited for an in-flight service call");
        setter.join().unwrap();
        assert_eq!(
            calls.recv_timeout(Duration::from_secs(5)).unwrap(),
            ("new".into(), 204)
        );
        wait_for(|| runner.stats().get("new").is_some_and(|s| s.applied == 1));
        assert!(calls.try_recv().is_err());
        assert!(!runner.stats().contains_key("old"));
    }

    #[test]
    fn rules_run_once_and_retry_when_the_service_backend_changes() {
        let (tx, calls) = mpsc::channel();
        let backend = Arc::new(AtomicU64::new(0));
        let runner = RuleWorker::start(FakeExecutor {
            backend: backend.clone(),
            calls: tx,
            gate: None,
        })
        .unwrap();
        runner.set_rules(vec![rule("one")]);
        runner.observe(&[target(101)]);
        calls.recv_timeout(Duration::from_secs(5)).unwrap();
        wait_for(|| runner.stats().get("one").is_some_and(|s| s.denied == 1));
        runner.observe(&[target(101)]);
        // A backend change rechecks the same live instance, replacing the old
        // permission-denied count instead of counting it twice.
        backend.store(2, Ordering::Relaxed);
        runner.observe(&[target(101)]);
        calls.recv_timeout(Duration::from_secs(5)).unwrap();
        wait_for(|| {
            runner
                .stats()
                .get("one")
                .is_some_and(|s| s.applied == 1 && s.denied == 0)
        });
        runner.observe(&[target(101)]);
        assert!(calls.recv_timeout(Duration::from_millis(50)).is_err());
    }

    #[test]
    fn disabling_cancels_the_rest_of_a_batch_and_the_unread_sample() {
        let (tx, calls) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let runner = RuleWorker::start(FakeExecutor {
            backend: Arc::new(AtomicU64::new(1)),
            calls: tx,
            gate: Some(gate),
        })
        .unwrap();
        runner.set_rules(vec![rule("first")]);
        runner.observe(&[target(101), target(102)]);
        assert_eq!(calls.recv_timeout(Duration::from_secs(5)).unwrap().1, 101);
        // The worker has received the first list but not the next.
        runner.observe(&[target(203)]);
        runner.set_rules(Vec::new());
        runner.set_rules(vec![rule("second")]);
        release.send(()).unwrap();
        wait_for(|| !runner.shared.lock().pending);
        // The next call must use a list observed after re-enabling.
        runner.observe(&[target(304)]);
        assert_eq!(
            calls.recv_timeout(Duration::from_secs(5)).unwrap(),
            ("second".to_owned(), 304)
        );
        wait_for(|| runner.stats().get("second").is_some_and(|s| s.applied == 1));
        assert!(!runner.stats().contains_key("first"));
    }

    #[test]
    fn an_in_flight_sample_cannot_cross_a_disabled_period() {
        let runner = RuleWorker::default();
        runner.set_rules(vec![rule("enabled")]);
        let old = runner.shared.lock().generation;
        runner.set_rules(Vec::new());
        runner.set_rules(vec![rule("again")]);
        runner.publish(
            old,
            Arc::from([Target {
                pid: 101,
                created: ProcessBirthMs::from_raw(10),
                name: "example.exe".into(),
                program: None,
            }]),
        );
        assert!(runner.shared.lock().targets.is_empty());
    }

    #[test]
    fn rules_that_do_nothing_compare_nothing() {
        let (calls, _) = mpsc::channel();
        let runner = RuleWorker::start(FakeExecutor {
            calls,
            backend: Arc::new(AtomicU64::new(1)),
            gate: None,
        })
        .unwrap();
        runner.set_rules(vec![ProcessRule {
            priority: None,
            ..rule("empty")
        }]);
        runner.observe(&[target(101)]);
        assert!(runner.shared.lock().targets.is_empty());
    }
}
