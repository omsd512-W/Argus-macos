//! Aggregate self measurements only. Reuse the sample and the UI's existing
//! cache counters without polling the OS or walking other processes' metadata.
use super::{App, Desktop};
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;

#[derive(Default)]
pub(super) struct Schedule {
    next: Option<Instant>,
    baseline: Option<(Instant, u64, bool)>,
}

impl Schedule {
    fn due(&mut self, now: Instant, urgent: bool) -> bool {
        if !urgent && self.next.is_some_and(|at| at > now) {
            return false;
        }
        self.next = Some(now + Duration::from_secs(15));
        true
    }

    fn reason(
        &mut self,
        now: Instant,
        footprint: u64,
        hidden: bool,
        wake: bool,
        quit: bool,
    ) -> Option<&'static str> {
        if quit {
            return Some("quit");
        }
        let reason = match self.baseline {
            None => "start",
            Some(_) if wake => "wake",
            Some((_, last, _)) if footprint.saturating_sub(last) >= (last / 4).max(64 * MIB) => {
                "growth"
            }
            Some((at, _, _)) if now.duration_since(at) >= Duration::from_secs(3600) => "periodic",
            Some((_, _, previous)) if hidden != previous => {
                // Toggling the window must not reset the growth threshold.
                self.baseline.as_mut()?.2 = hidden;
                return Some(if hidden { "hidden" } else { "shown" });
            }
            _ => return None,
        };
        self.baseline = Some((now, footprint, hidden));
        Some(reason)
    }
}

impl Desktop {
    pub(super) fn log_memory(&mut self, quit: bool, cx: &App) {
        if self.options.fixture.is_some() || !log::log_enabled!(log::Level::Info) {
            return;
        }
        let now = Instant::now();
        let wake = crate::macos_native::take_wake();
        if !self.memory_log.due(now, wake || quit) {
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let Some(own) = snapshot
            .processes
            .iter()
            .find(|p| p.pid == std::process::id() && !p.counters_pending)
        else {
            return;
        };
        let hidden = self.hidden_since.is_some();
        let Some(reason) = self
            .memory_log
            .reason(now, own.private_ws, hidden, wake, quit)
        else {
            return;
        };
        let caches = if matches!(reason, "hidden" | "shown") {
            None
        } else {
            let icons = self.process.icons.borrow().memory_snapshot(cx);
            let tables = self.table_memory(cx);
            let timeline = self.charts.timeline.memory_snapshot();
            let charts = super::charts::memory_snapshot(cx);
            Some(serde_json::json!({
                "iconBytes": icons["decodedPixelBytes"], "tableBytes": tables["cellAndNameCapacityBytes"],
                "glyphBytes": tables["shapeRunAndGlyphCapacityBytes"], "timelineBytes": timeline["sampleCapacityBytes"],
                "chartBytes": charts["displayedBytes"], "pendingCharts": charts["pendingTasks"],
            }))
        };
        log::info!(
            "memory {}",
            serde_json::json!({
                "reason": reason, "hidden": hidden, "footprintBytes": own.private_ws,
                "residentBytes": own.working_set, "threads": own.thread_count(),
                "processCount":snapshot.processes.len(), "cacheEstimates":caches
            })
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{Duration, Instant, MIB, Schedule};

    #[test]
    fn movement_and_visibility_do_not_hide_growth() {
        let mut s = Schedule::default();
        let t = Instant::now();
        assert!(s.due(t, false));
        assert!(!s.due(t, false));
        assert_eq!(s.reason(t, 400 * MIB, false, false, false), Some("start"));
        assert_eq!(s.reason(t, 470 * MIB, false, false, false), None);
        assert_eq!(s.reason(t, 470 * MIB, true, false, false), Some("hidden"));
        assert_eq!(s.reason(t, 500 * MIB, true, false, false), Some("growth"));
        assert_eq!(s.reason(t, 500 * MIB, true, true, false), Some("wake"));
        assert_eq!(
            s.reason(t + Duration::from_secs(3600), 500 * MIB, true, false, false),
            Some("periodic")
        );
        assert_eq!(s.reason(t, 500 * MIB, true, false, true), Some("quit"));
    }
}
