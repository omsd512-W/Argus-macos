//! Host-side workers. Sampling only hands off small process identities and
//! reads completed network frames; it never waits for a service round trip.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;

use argus_core::actions::ActionError;
use argus_core::process::ProcessRow;
use argus_core::rules::{self, Candidate, ProcessRule, RuleExecutor, RuleOutcome, RuleWorker};
use argus_core::{ProcessBirthMs, Snapshot};

use crate::NetworkFrame;
use crate::poller::HostSnapshotPoller;
use crate::protocol::ApplyRuleOp;
use crate::util::Handle;

const TIMEOUT: Duration = Duration::from_secs(2);

struct ServiceExecutor {
    elevated: bool,
    pipe: &'static str,
    route: Result<Option<(u32, Arc<Handle>)>, u32>,
    /// A service process that speaks another protocol. It refuses rules
    /// without running them, so they run here while it keeps running.
    outdated: Option<u32>,
}

impl RuleExecutor for ServiceExecutor {
    fn refresh(&mut self) -> u64 {
        self.route = if self.elevated {
            Ok(None)
        } else {
            crate::service().pinned()
        };
        // Known from this executor's own refusal, or from another client's.
        if matches!(&self.route, Ok(Some((pid, _))) if self.outdated == Some(*pid) || crate::service().outdated(*pid))
        {
            self.route = Ok(None);
        }
        match &self.route {
            Ok(None) => 0,
            Err(_) => 1,
            Ok(Some((pid, _))) => u64::from(*pid) + 2,
        }
    }

    fn execute(
        &mut self,
        rule: &ProcessRule,
        target: &Candidate<'_>,
        _current: &dyn Fn() -> bool,
    ) -> RuleOutcome {
        RuleOutcome::Whole(self.apply(rule, target.pid, target.created))
    }
}

impl ServiceExecutor {
    fn apply(
        &mut self,
        rule: &ProcessRule,
        pid: u32,
        created: ProcessBirthMs,
    ) -> Result<(), ActionError> {
        // The rule's count needs no more than that it failed.
        let server = self.route.as_ref().map_err(|_| ActionError::Failed)?;
        let Some((server, handle)) = server.as_ref() else {
            return rules::apply_rule(rule, pid, created);
        };
        let server = *server;
        match crate::pipe::call_pinned(
            self.pipe,
            handle,
            server,
            ApplyRuleOp {
                pid,
                create_time: created,
                priority: rule.priority,
                efficiency: rule.efficiency,
            },
            TIMEOUT,
        ) {
            Ok(result) => result,
            // Nothing ran. The next refresh reports a local executor, so the
            // engine checks every process again.
            Err(crate::util::INCOMPATIBLE) => {
                self.outdated = Some(server);
                crate::service().mark_outdated(server, handle);
                self.route = Ok(None);
                rules::apply_rule(rule, pid, created)
            }
            Err(e) => {
                if crate::verified::should_invalidate(e) {
                    crate::service().invalidate_pid(server);
                }
                self.route = Err(e);
                argus_core::diagnostics::warn(
                    "process rule through privileged service",
                    argus_core::diagnostics::code(e),
                );
                Err(ActionError::Failed)
            }
        }
    }
}

#[derive(Default)]
pub struct RuleRunner(RuleWorker);

impl std::ops::Deref for RuleRunner {
    type Target = RuleWorker;
    fn deref(&self) -> &RuleWorker {
        &self.0
    }
}

impl RuleRunner {
    pub fn inactive() -> Self {
        Self::default()
    }

    pub fn spawn(elevated: bool) -> Self {
        Self(
            RuleWorker::start(ServiceExecutor {
                elevated,
                pipe: crate::PIPE_NAME,
                route: Ok(None),
                outdated: None,
            })
            .expect("spawn rule worker"),
        )
    }
}

#[derive(Default)]
struct Rates {
    previous: Option<Arc<NetworkFrame>>,
    identities: HashMap<u32, ProcessBirthMs>,
    values: HashMap<u32, (ProcessBirthMs, u64, u64)>,
    old_scratch: HashMap<u32, (u64, u64, u64)>,
    current_scratch: HashMap<u32, ProcessBirthMs>,
}

impl Rates {
    fn apply(&mut self, frame: Arc<NetworkFrame>, processes: &mut [ProcessRow]) {
        let same_epoch = self
            .previous
            .as_ref()
            .filter(|p| p.epoch == frame.epoch && p.elapsed_us <= frame.elapsed_us);
        let advance = same_epoch.is_none_or(|p| {
            argus_core::net_process::rate_window_ready(Duration::from_micros(
                frame.elapsed_us - p.elapsed_us,
            ))
        });
        if same_epoch.is_none() {
            self.values.clear();
        }
        if let Some(previous) = same_epoch
            && advance
        {
            self.old_scratch.clear();
            let old_reserve = previous.counters.len() + 32;
            if self.old_scratch.capacity() > old_reserve * 2 {
                self.old_scratch.shrink_to(old_reserve);
            }
            self.old_scratch.extend(
                previous
                    .counters
                    .iter()
                    .map(|&(pid, generation, _, sent, received)| {
                        (pid, (generation, sent, received))
                    }),
            );
            self.current_scratch.clear();
            let proc_reserve = processes.len() + 32;
            if self.current_scratch.capacity() > proc_reserve * 2 {
                self.current_scratch.shrink_to(proc_reserve);
            }
            self.current_scratch
                .extend(processes.iter().map(|p| (p.pid, p.create_time)));
            let elapsed = frame.elapsed_us - previous.elapsed_us;
            let prev_vals = self.values.len();
            self.values.clear();
            let val_reserve = prev_vals + 32;
            if self.values.capacity() > val_reserve * 2 {
                self.values.shrink_to(val_reserve);
            }
            for &(pid, generation, first_us, sent, received) in &frame.counters {
                let Some(&created) = self
                    .current_scratch
                    .get(&pid)
                    .filter(|&&c| self.identities.get(&pid) == Some(&c))
                else {
                    continue;
                };
                let baseline = match self.old_scratch.get(&pid) {
                    Some(&(g, s, r)) if g == generation => Some((s, r)),
                    _ if first_us > previous.elapsed_us => Some((0, 0)),
                    _ => None,
                };
                let Some((s, r)) = baseline else {
                    continue;
                };
                let (Some(sent), Some(received)) = (sent.checked_sub(s), received.checked_sub(r))
                else {
                    continue;
                };
                let rate = |bytes: u64| {
                    ((u128::from(bytes) * 1_000_000) / u128::from(elapsed)).min(u64::MAX as u128)
                        as u64
                };
                self.values
                    .insert(pid, (created, rate(sent), rate(received)));
            }
        }
        for p in processes.iter_mut() {
            p.net_sent = 0;
            p.net_received = 0;
            if let Some(&(created, sent, received)) = self.values.get(&p.pid)
                && created == p.create_time
            {
                p.net_sent = sent;
                p.net_received = received;
            }
        }
        if advance {
            self.identities.clear();
            let proc_reserve = processes.len() + 32;
            if self.identities.capacity() > proc_reserve * 2 {
                self.identities.shrink_to(proc_reserve);
            }
            self.identities
                .extend(processes.iter().map(|p| (p.pid, p.create_time)));
            self.previous = Some(frame);
        }
    }
}

pub struct NetworkClient {
    poller: HostSnapshotPoller<Option<Arc<NetworkFrame>>>,
    rates: Rates,
}

impl NetworkClient {
    pub fn spawn() -> Self {
        let mut diagnostics = crate::pipe::Probe::default();
        Self::with_reader(move || {
            let (pid, frame) = crate::util::stage(
                "network snapshot request",
                crate::service().call_with_pid(
                    crate::PIPE_NAME,
                    crate::protocol::NetworkSnapshotOp,
                    TIMEOUT,
                ),
            )
            .ok()??;
            if frame.is_none() {
                diagnostics.collect(pid);
            }
            frame
        })
    }

    fn with_reader(mut read: impl FnMut() -> Option<NetworkFrame> + Send + 'static) -> Self {
        Self {
            poller: HostSnapshotPoller::spawn_triggered("argus-network-client", move || {
                read().map(Arc::new)
            }),
            rates: Rates::default(),
        }
    }

    /// Called only by the sampler; this never performs IPC or waits for it.
    pub fn enrich(&mut self, snapshot: &mut Snapshot, interval: Duration) {
        if snapshot.process_network {
            self.rates = Rates::default();
            return;
        }
        self.poller.trigger();
        let frame = self
            .poller
            .poll_latest()
            .filter(|cached| cached.received.elapsed() <= interval * 2 + TIMEOUT)
            .and_then(|cached| cached.value.clone());
        if let Some(frame) = frame {
            self.rates.apply(frame, &mut snapshot.processes);
            snapshot.process_network = true;
        } else {
            self.rates = Rates::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use argus_core::actions::Priority;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    fn rule(id: &str) -> ProcessRule {
        ProcessRule {
            id: id.into(),
            name: "example.exe".into(),
            enabled: true,
            priority: Some(Priority::Idle),
            efficiency: None,
        }
    }

    fn wait_for(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "worker did not finish");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn rules_run_here_while_the_service_is_outdated() {
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
        let name = crate::pipe_server::tests::name();
        // Answers the rule's request (dropped) and the Ping after it; a third
        // request would find no listener and fail.
        let server = crate::pipe_server::tests::dropping_server(&name, crate::PROTOCOL - 1, 2);
        let service = std::process::id();
        let handle = Arc::new(Handle(
            unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, service) }.unwrap(),
        ));
        let mut executor = ServiceExecutor {
            elevated: false,
            pipe: Box::leak(name.into_boxed_str()),
            route: Ok(Some((service, handle))),
            outdated: None,
        };
        // No action: applying it here changes nothing, and succeeds.
        let rule = ProcessRule {
            priority: None,
            ..rule("noop")
        };
        executor
            .apply(&rule, service, ProcessBirthMs::KERNEL_BOOT)
            .unwrap();
        assert_eq!(server.join().unwrap(), ["ApplyRule", "Ping"]);
        assert!(executor.route.as_ref().unwrap().is_none());
        assert_eq!(executor.outdated, Some(service));
        executor
            .apply(&rule, service, ProcessBirthMs::KERNEL_BOOT)
            .unwrap();
    }

    fn process(pid: u32, created: i64) -> ProcessRow {
        ProcessRow {
            pid,
            create_time: ProcessBirthMs::from_raw(created),
            name: "example.exe".into(),
            gpu_dedicated: Some(0),
            gpu_shared: Some(0),
            threads: 1,
            handles: 1,
            session_id: 1,
            base_priority: 8,
            ..Default::default()
        }
    }

    fn frame(epoch: &str, seconds: u64, bytes: u64) -> Arc<NetworkFrame> {
        Arc::new(NetworkFrame {
            epoch: epoch.into(),
            elapsed_us: seconds * 1_000_000,
            counters: vec![(42, 1, 1, bytes, bytes * 2)],
        })
    }

    #[test]
    fn rates_use_source_time_and_prime_after_restarts_or_pid_reuse() {
        let mut rates = Rates::default();
        let mut processes = vec![process(42, 10)];
        rates.apply(frame("a", 1, 5000), &mut processes);
        assert_eq!(processes[0].net_sent, 0);
        rates.apply(frame("a", 2, 6000), &mut processes);
        assert_eq!(
            (processes[0].net_sent, processes[0].net_received),
            (1000, 2000)
        );
        // A fast UI refresh must neither count the same bytes twice nor flash 0.
        rates.apply(frame("a", 2, 6000), &mut processes);
        assert_eq!(processes[0].net_sent, 1000);
        // Hidden windows sample every five seconds.
        rates.apply(frame("a", 7, 11000), &mut processes);
        assert_eq!(processes[0].net_sent, 1000);
        processes[0].create_time = ProcessBirthMs::from_raw(20);
        rates.apply(frame("a", 7, 11000), &mut processes);
        assert_eq!(processes[0].net_sent, 0);
        rates.apply(frame("a", 8, 90000), &mut processes);
        assert_eq!(processes[0].net_sent, 0);
        rates.apply(frame("a", 9, 91000), &mut processes);
        assert_eq!(processes[0].net_sent, 1000);
        rates.apply(frame("b", 1, 900000), &mut processes);
        assert_eq!(processes[0].net_sent, 0);
        rates.apply(frame("b", 2, 901000), &mut processes);
        assert_eq!(processes[0].net_sent, 1000);
    }

    #[test]
    fn half_second_samples_compute_distinct_rates_and_clear_when_idle() {
        let mut rates = Rates::default();
        let mut processes = vec![process(42, 10)];
        for tick in 0..10 {
            rates.apply(
                Arc::new(NetworkFrame {
                    epoch: "half-second".into(),
                    elapsed_us: 1_000_000 + tick * 500_000,
                    counters: vec![(42, 1, 1, tick * tick * 250, tick * tick * 500)],
                }),
                &mut processes,
            );
            if tick >= 1 {
                assert_eq!(
                    (processes[0].net_sent, processes[0].net_received),
                    ((2 * tick - 1) * 500, (2 * tick - 1) * 1000),
                    "tick {tick}"
                );
            }
        }
        for tick in 10..14 {
            rates.apply(
                Arc::new(NetworkFrame {
                    epoch: "half-second".into(),
                    elapsed_us: 1_000_000 + tick * 500_000,
                    counters: vec![(42, 1, 1, 20250, 40500)],
                }),
                &mut processes,
            );
            assert_eq!((processes[0].net_sent, processes[0].net_received), (0, 0));
        }
    }

    #[test]
    fn fast_network_frames_tolerate_clock_jitter_and_clear_on_new_epoch() {
        let mut rates = Rates::default();
        let mut processes = vec![process(42, 10)];
        let sample = |epoch: &str, us, bytes| {
            Arc::new(NetworkFrame {
                epoch: epoch.into(),
                elapsed_us: us,
                counters: vec![(42, 1, 0, bytes, bytes * 2)],
            })
        };
        rates.apply(sample("a", 1_000_000, 0), &mut processes);
        rates.apply(sample("a", 1_500_000, 500_000), &mut processes);
        rates.apply(sample("a", 1_999_000, 999_000), &mut processes);
        assert_eq!(processes[0].net_sent, 1_000_000);
        rates.apply(sample("a", 1_999_000, 999_000), &mut processes);
        assert_eq!(processes[0].net_sent, 1_000_000);
        rates.apply(sample("a", 2_200_000, 999_000), &mut processes);
        assert_eq!(processes[0].net_sent, 1_000_000);
        rates.apply(sample("a", 2_500_000, 999_000), &mut processes);
        assert_eq!(processes[0].net_sent, 0);
        rates.apply(sample("b", 10, 0), &mut processes);
        assert_eq!(processes[0].net_sent, 0);
    }

    #[test]
    fn newly_active_process_counters_start_from_zero() {
        let mut rates = Rates::default();
        let mut processes = vec![process(42, 10)];
        rates.apply(
            Arc::new(NetworkFrame {
                epoch: "a".into(),
                elapsed_us: 1_000_000,
                counters: vec![],
            }),
            &mut processes,
        );
        rates.apply(
            Arc::new(NetworkFrame {
                epoch: "a".into(),
                elapsed_us: 2_000_000,
                counters: vec![(42, 1, 2_000_000, 1000, 2000)],
            }),
            &mut processes,
        );
        assert_eq!(
            (processes[0].net_sent, processes[0].net_received),
            (1000, 2000)
        );
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            seq: 1,
            timestamp: 0,
            system: Default::default(),
            hardware: Default::default(),
            processes: vec![process(42, 10)],
            sessions: Vec::new(),
            leaks: Vec::new(),
            windows: Vec::new(),
            process_network: false,
        }
    }

    #[test]
    fn network_reads_do_not_block_sampling_and_stale_frames_are_hidden() {
        let (started, entered) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let mut gate = Some(gate);
        let available = Arc::new(AtomicBool::new(true));
        let flag = available.clone();
        let mut client = NetworkClient::with_reader(move || {
            if let Some(gate) = gate.take() {
                started.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            flag.load(Ordering::Relaxed)
                .then(|| (*frame("a", 1, 5000)).clone())
        });
        client.enrich(&mut snapshot(), Duration::from_secs(1));
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let start = Instant::now();
        for _ in 0..100 {
            client.enrich(&mut snapshot(), Duration::from_secs(1));
        }
        release.send(()).unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
        wait_for(|| {
            client
                .poller
                .cache()
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|c| c.value.is_some())
        });
        let mut s = snapshot();
        client.enrich(&mut s, Duration::from_secs(1));
        assert!(s.process_network);
        available.store(false, Ordering::Relaxed);
        client.enrich(&mut snapshot(), Duration::from_secs(1));
        wait_for(|| {
            client
                .poller
                .cache()
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|c| c.value.is_none())
        });
        // A concurrent cache write may make try_lock retain the previous frame
        // for one sample. Wait for the sampler to observe the completed read.
        wait_for(|| {
            let mut s = snapshot();
            client.enrich(&mut s, Duration::from_secs(1));
            !s.process_network
        });
        // A wedged server also expires without waiting for its I/O timeout.
        let stale = crate::poller::CachedSnapshot {
            value: Some(frame("a", 1, 50)),
            received: Instant::now() - Duration::from_secs(20),
        };
        *client.poller.last_mut() = Some(stale.clone());
        let cache = client.poller.cache().clone();
        let mut guard = cache.lock().unwrap();
        *guard = Some(stale);
        let mut s = snapshot();
        client.enrich(&mut s, Duration::from_secs(5));
        assert!(!s.process_network);
        drop(guard);
    }
}
