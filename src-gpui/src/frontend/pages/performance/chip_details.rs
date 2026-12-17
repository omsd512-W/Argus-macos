//! Apple silicon detail cards. All plots read the same rolling timeline as
//! the overview, including samples taken before the user opened the page.
use super::*;
use argus_core::hardware::GpuStats;

struct Plot {
    path: String,
    title: String,
    format: MetricFormat,
}

impl Plot {
    fn new(path: impl Into<String>, title: String, format: MetricFormat) -> Self {
        Self {
            path: path.into(),
            title,
            format,
        }
    }

    fn scale(&self) -> Option<Scale> {
        match self.format {
            MetricFormat::RoundPercent => Some(Scale::Fixed(100.)),
            MetricFormat::Celsius => Some(Scale::Round {
                floor: 100.,
                unit: "°C",
            }),
            MetricFormat::Watts => Some(Scale::Round {
                floor: 1.,
                unit: "W",
            }),
            _ => None,
        }
    }
}

/// Where three readings fit on one row, four still look better two by two.
fn columns(width: f32, count: usize) -> u16 {
    if width >= 800. && count == 3 {
        3
    } else if width >= 510. && count > 1 {
        2
    } else {
        1
    }
}

impl Desktop {
    fn chip_width(&self, window: &Window) -> f32 {
        (self.detail_width(window) - 34.) * 13. / f32::from(theme::font(13.))
    }

    fn chip_plots(
        &self,
        title: &str,
        source: Option<String>,
        color: Hsla,
        plots: impl IntoIterator<Item = Plot>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let snapshot = self.snapshot.as_deref()?;
        let samples = motion::config()["chartSamples"]
            .as_f64()
            .expect("chart samples");
        let from = snapshot.timestamp as f64 - self.interval as f64 * (samples - 1.);
        let height = self
            .perf_card_height(window)
            .unwrap_or_else(|| window.viewport_size().height);
        let height = px((f32::from(height) * 0.22).clamp(110., 210.));
        let charts = plots
            .into_iter()
            .filter_map(|plot| {
                let key = model::SeriesKey::from_path(snapshot, &plot.path)?;
                // A brief miss leaves a gap. The timeline also keeps the
                // predecessor outside the visible window for interpolation;
                // that point alone must not keep an empty chart on screen.
                let series = self.charts.timeline.samples.get(&key)?;
                let (_, latest) = series.back()?;
                if latest.is_none()
                    && !series
                        .iter()
                        .rev()
                        .take_while(|(t, _)| *t >= from)
                        .any(|(_, v)| v.is_some())
                {
                    return None;
                }
                let value = latest.map(|v| plot.format.value(v)).unwrap_or_else(missing);
                let caption = format!("{} · {value}", plot.title);
                let scale = plot.scale();
                Some(self.chart_view(
                    &format!("chip-{}", plot.path),
                    &[Line::new(plot.path, color).label(plot.title)],
                    scale,
                    height,
                    Look::boxed(caption).format(plot.format),
                    cx,
                ))
            })
            .collect::<Vec<_>>();
        if charts.is_empty() {
            return None;
        }
        let grid = div()
            .grid()
            .grid_cols(columns(self.chip_width(window), charts.len()))
            .gap(px(16.))
            .children(charts);
        Some(self.card(label(title), None, source, false, grid))
    }

    pub(super) fn memory_details(
        &self,
        snapshot: &argus_core::Snapshot,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let sys = &snapshot.system;
        let p = self.nav.palette;
        let mut values = Vec::new();
        let mut bytes = |name: &str, value: u64| {
            let (amount, unit) = split(theme::memory(value as f64));
            values.push(
                self.sensor_reading(label(name), amount, unit.as_deref().unwrap_or_default())
                    .into_any_element(),
            );
        };
        if sys.mem_total > 0 && sys.mem_used.checked_add(sys.mem_available) == Some(sys.mem_total) {
            bytes("performance.memory.inUse", sys.mem_used);
            bytes("performance.memory.available", sys.mem_available);
            bytes("performance.memory.cached", sys.cached);
        }
        for (key, value) in [
            ("performance.memory.wired", sys.mem_wired),
            (
                "performance.memory.compressed",
                sys.memory_compression.map(|c| c.resident),
            ),
            ("performance.memory.swapUsed", sys.swap_used),
            ("performance.memory.swapTotal", sys.swap_total),
        ] {
            if let Some(value) = value {
                bytes(key, value);
            }
        }
        if let Some(level) = sys.memory_pressure {
            values.insert(
                0,
                self.sensor_reading(
                    label("performance.memory.pressure.title"),
                    pressure::name(level),
                    "",
                )
                .when_some(pressure::tint(level, &p), |d, color| d.text_color(color))
                .into_any_element(),
            );
        }
        let note = |s: String| {
            div()
                .text_size(theme::font(12.))
                .text_color(p.muted)
                .child(s)
        };
        let body = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .when(values.is_empty(), |body| body.child(note(missing())))
            .child(self.reading_grid(values, self.chip_width(window)))
            .children(sys.memory_pressure.map(|level| note(pressure::hint(level))))
            .children(sys.memory_compression.map(|c| {
                note(tr!(
                    "performance.memory.compressedSaving",
                    stored = theme::memory(c.stored as f64),
                    saved = theme::memory(c.stored.saturating_sub(c.resident) as f64)
                ))
            }));
        let memory = self.card(
            label("performance.memory.unified"),
            None,
            (sys.mem_total > 0).then(|| theme::memory(sys.mem_total as f64)),
            false,
            body,
        );
        let compression = self.chip_plots(
            "performance.memory.compressionSwap",
            None,
            p.memory,
            [
                Plot::new(
                    "system.compressed",
                    label("performance.memory.compressed"),
                    MetricFormat::Memory,
                ),
                Plot::new(
                    "system.swapUsed",
                    label("performance.memory.swapUsed"),
                    MetricFormat::Memory,
                ),
            ],
            window,
            cx,
        );
        let power = self.chip_plots(
            "performance.cpu.metrics.memoryWatts",
            None,
            p.memory,
            [Plot::new(
                "hardware.power.memory",
                label("performance.cpu.power"),
                MetricFormat::Watts,
            )],
            window,
            cx,
        );
        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(memory)
            .children(compression)
            .children(power)
            .into_any_element()
    }

    pub(super) fn gpu_details(
        &self,
        gpu: &GpuStats,
        prefix: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let color = self.nav.palette.gpu;
        let engines = gpu.info.engines.iter().enumerate().map(|(i, name)| {
            Plot::new(
                format!("{prefix}.engines.{i}"),
                name.clone(),
                MetricFormat::RoundPercent,
            )
        });
        let mut cards = Vec::new();
        cards.extend(self.chip_plots(
            "performance.gpu.engineUtilization",
            None,
            color,
            engines,
            window,
            cx,
        ));
        let readings = [
            ("boardPower", "performance.gpu.power", MetricFormat::Watts),
            (
                "temperature",
                "performance.gpu.temperature",
                MetricFormat::Celsius,
            ),
            (
                "clockMhz",
                "performance.gpu.coreClock",
                MetricFormat::Unit("MHz", 0),
            ),
            (
                "sharedUsed",
                "performance.gpu.sharedMemory",
                MetricFormat::Memory,
            ),
        ]
        .map(|(field, key, format)| Plot::new(format!("{prefix}.{field}"), label(key), format));
        let source = gpu.power_source.map(|s| {
            let source = label(&format!("performance.gpu.sources.{}", s.as_str()));
            format!("{} · {source}", label("performance.gpu.powerSource"))
        });
        cards.extend(self.chip_plots(
            "performance.gpu.sensors",
            source,
            color,
            readings,
            window,
            cx,
        ));
        if cards.is_empty() {
            return self.perf_note(label("performance.gpu.noSensors"));
        }
        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .children(cards)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::columns;

    #[test]
    fn narrow_cards_stack_and_four_measurements_stay_balanced() {
        assert_eq!(columns(340., 2), 1);
        assert_eq!(columns(600., 2), 2);
        assert_eq!(columns(900., 3), 3);
        assert_eq!(columns(900., 4), 2);
        assert_eq!(columns(900., 1), 1);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod device_tabs {
    use super::{
        Desktop, DevicePage, FrontendAction, Host, Options,
        prefs::{self, PrefsFileExt as _},
    };
    use gpui_test::{
        AppContext as _, Context, Entity, IntoElement, Modifiers, Render, TestAppContext,
        VisualTestContext, Window, WindowHandle, px, size,
    };
    use serde_json::json;

    struct Page(Entity<Desktop>);

    impl Render for Page {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.0.update(cx, |desktop, cx| {
                let device = desktop
                    .listed_devices()
                    .into_iter()
                    .find(|d| d.id == desktop.perf.device)
                    .unwrap();
                desktop.device_view(&device, window, cx)
            })
        }
    }

    fn draw(window: WindowHandle<Page>, cx: &mut TestAppContext) {
        cx.update_window(window.into(), |_, win, cx| {
            win.refresh();
            win.draw(cx).clear(cx);
        })
        .unwrap();
    }

    fn click(window: WindowHandle<Page>, cx: &mut TestAppContext, key: &str, page: DevicePage) {
        draw(window, cx);
        let tab = usize::from(page == DevicePage::Details);
        let at = window
            .update(cx, |view, _, cx| {
                view.0.read(cx).nav.anchors.borrow()[format!("seg:{key}:{tab}").as_str()].center()
            })
            .unwrap();
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        visual.simulate_click(at, Modifiers::default());
        draw(window, cx);
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.0.read(cx).hardware_page(key), page)
            })
            .unwrap();
    }

    #[test]
    fn memory_and_gpu_tabs_switch_independently_with_live_plots() {
        let dir = tempfile::tempdir().unwrap();
        let id = "dev.argus.taskmanager.test.chip-details";
        let host = Host::for_test(id, dir.path());
        let fixture = dir.path().join("snapshot.json");
        let snapshot = json!({
            "timestamp": 2000,
            "system": {
                "memTotal": 17179869184u64, "memUsed": 10737418240u64, "memAvailable": 6442450944u64,
                "memWired": 1073741824, "swapUsed": 0, "swapTotal": 0, "memoryPressure": "normal",
                "memoryCompression":{"resident":2048, "stored":8192}
            },
            "hardware": {
                "power":{"memory":1.5},
                "gpus":[{
                    "info":{"id":"0","name":"Contoso","engines":["Renderer","Tiler"], "sharedTotal":17179869184u64},
                    "engines":[35,0],"sharedUsed":1073741824, "boardPower":0, "temperature":48, "clockMhz":800
                }]
            }
        });
        std::fs::write(&fixture, json!({"snapshot":snapshot}).to_string()).unwrap();
        let options = Options {
            hidden: true,
            identifier: id.into(),
            fixture: Some(fixture),
            page: "performance".into(),
            stop_after: None,
            test: false,
            control_stdin: false,
            width: 640.,
            height: 480.,
        };
        let mut preferences = prefs::Prefs::load(dir.path().join("preferences.json"));
        preferences.restore_in_memory([("perfDevice".into(), json!("memory"))].into());
        let mut cx = TestAppContext::single();
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(640.), px(480.)), |win, cx| {
            Page(cx.new(|cx| Desktop::new(host, options, preferences, win, cx)))
        });
        click(window, &mut cx, "memoryPage", DevicePage::Details);
        window
            .update(&mut cx, |view, win, cx| {
                view.0.update(cx, |desktop, cx| {
                    assert_eq!(desktop.hardware_page("gpuPage"), DevicePage::Overview);
                    for path in [
                        "system.swapUsed",
                        "system.compressed",
                        "hardware.power.memory",
                    ] {
                        assert_eq!(
                            desktop.chart_series(&format!("chip-{path}")),
                            Some(1),
                            "{path}"
                        );
                    }
                    desktop.act(FrontendAction::Device("gpu:0".into()), win, cx);
                });
            })
            .unwrap();
        click(window, &mut cx, "gpuPage", DevicePage::Details);
        window
            .update(&mut cx, |view, _, cx| {
                for field in [
                    "engines.0",
                    "engines.1",
                    "sharedUsed",
                    "clockMhz",
                    "boardPower",
                    "temperature",
                ] {
                    assert_eq!(
                        view.0
                            .read(cx)
                            .chart_series(&format!("chip-hardware.gpus.0.{field}")),
                        Some(1),
                        "{field}"
                    );
                }
            })
            .unwrap();
        click(window, &mut cx, "gpuPage", DevicePage::Overview);
        window
            .update(&mut cx, |view, _, cx| {
                assert_eq!(
                    view.0.read(cx).hardware_page("memoryPage"),
                    DevicePage::Details
                );
            })
            .unwrap();
        // A second render with empty telemetry must not manufacture zero
        // readings. Keep the adapter, remove the sources, age out old values.
        window
            .update(&mut cx, |view, win, cx| {
                view.0.update(cx, |desktop, cx| {
                    let mut sample = argus_core::Snapshot {
                        timestamp: 180_000,
                        ..Default::default()
                    };
                    let mut gpu = argus_core::hardware::GpuStats {
                        shared_missing: true,
                        ..Default::default()
                    };
                    std::sync::Arc::get_mut(&mut gpu.info).unwrap().id = "0".into();
                    sample.hardware.gpus.push(gpu);
                    for timestamp in [180_000, 181_000] {
                        sample.timestamp = timestamp;
                        desktop.accept_snapshot(std::sync::Arc::new(sample.clone()), win, cx);
                    }
                    desktop.charts.active.borrow_mut().clear();
                });
            })
            .unwrap();
        click(window, &mut cx, "gpuPage", DevicePage::Details);
        window
            .update(&mut cx, |view, _, cx| {
                assert!(
                    !view
                        .0
                        .read(cx)
                        .charts
                        .active
                        .borrow()
                        .iter()
                        .any(|id| id.starts_with("chip-hardware.gpus."))
                );
            })
            .unwrap();
        prefs::flush(std::time::Duration::from_secs(2));
    }
}
