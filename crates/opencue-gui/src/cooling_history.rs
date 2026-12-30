use std::fmt::Write;

use opencue_core::render::fmt_temp;
use opencue_core::telemetry::{
    COOLING_HISTORY_MS, COOLING_SAMPLE_MS, CoolingEvent, CoolingEventKind, CoolingHistory, CoolingSample,
};
use slint::{Color, ModelRc, VecModel};

use crate::{AppWindow, HistoryChartData, HistoryMarker, HistoryMetric, HistorySeries, ss, strings};

type Metric = (&'static str, u32, fn(&CoolingSample) -> Option<f32>);
const TEMPERATURES: [Metric; 3] =
    [("Liquid", 0x00c8ff, |s| s.liquid_temp), ("CPU", 0xffad66, |s| s.cpu_temp), ("GPU", 0xca9aff, |s| s.gpu_temp)];
const UTILIZATION: [Metric; 2] = [("CPU", 0xffad66, |s| s.cpu_load), ("GPU", 0xca9aff, |s| s.gpu_load)];

fn selected_temperatures(filter: i32) -> impl Iterator<Item = Metric> {
    TEMPERATURES
        .into_iter()
        .enumerate()
        .filter_map(move |(i, metric)| (filter == 0 || filter == i as i32 + 1).then_some(metric))
}

fn window_ms(ui: &AppWindow) -> u64 {
    match ui.get_history_window() {
        0 => 5 * 60 * 1000,
        1 => 15 * 60 * 1000,
        _ => COOLING_HISTORY_MS,
    }
}

fn visible_samples(history: &CoolingHistory, window: u64) -> &[CoolingSample] {
    let first = history.samples.partition_point(|sample| sample.at_ms < history.now_ms.saturating_sub(window));
    &history.samples[first..]
}

fn temperature(value: Option<f32>, fahrenheit: bool) -> Option<f32> {
    value.map(|v| if fahrenheit { v * 9.0 / 5.0 + 32.0 } else { v }).filter(|v| v.is_finite())
}

fn event_position(event: &CoolingEvent, now: u64, window: u64) -> Option<f32> {
    let age = now.checked_sub(event.at_ms)?;
    (age <= window).then_some(1.0 - age as f32 / window as f32)
}

fn event_color(kind: &CoolingEventKind) -> Color {
    Color::from_argb_encoded(match kind {
        CoolingEventKind::ActiveProfileChanged { .. } => 0xff8db8ff,
        CoolingEventKind::FullSpeedStarted { .. } => 0xffff6c7c,
        CoolingEventKind::FullSpeedEnded => 0xff44d99e,
    })
}

fn event_description(kind: &CoolingEventKind, fahrenheit: bool) -> String {
    match kind {
        CoolingEventKind::ActiveProfileChanged { from, to } => format!("Profile changed from {from} to {to}"),
        CoolingEventKind::FullSpeedStarted { cpu_temp, liquid_temp } => {
            let readings = [("CPU", *cpu_temp), ("liquid", *liquid_temp)]
                .into_iter()
                .filter_map(|(label, temp)| temp.map(|v| format!("{label} {}", fmt_temp(Some(v), fahrenheit))))
                .collect::<Vec<_>>()
                .join(", ");
            format!("Full-speed override ({readings})")
        }
        CoolingEventKind::FullSpeedEnded => "Full-speed override ended".into(),
    }
}

pub fn sync(ui: &AppWindow, history: &CoolingHistory, channel: &str, fahrenheit: bool) {
    let window = window_ms(ui);
    let samples = visible_samples(history, window);
    let unit = if fahrenheit { "°F" } else { "°C" };
    let mut temp_metrics = Vec::new();
    let mut temps = Vec::new();
    let mut low = f32::INFINITY;
    let mut high = f32::NEG_INFINITY;
    for (label, color, read) in selected_temperatures(ui.get_history_sensor()) {
        let tint = Color::from_argb_encoded(0xff000000 | color);
        let values = readings(samples, |sample| temperature(read(sample), fahrenheit));
        let bounds = bounds(&values);
        if let Some((min, max)) = bounds {
            low = low.min(min);
            high = high.max(max);
        }
        temp_metrics.push(HistoryMetric { label: ss(label), tint, range: ss(range(bounds, 1, unit)) });
        temps.push((tint, values));
    }
    let bottom = if low.is_finite() { ((low - 2.0) / 5.0).floor() * 5.0 } else { 0.0 };
    let step = ((high + 2.0 - bottom) / 4.0).ceil().max(2.0);
    ui.set_history_temp_metrics(ModelRc::new(VecModel::from(temp_metrics)));
    ui.set_history_temps(chart(history.now_ms, window, temps, bottom, step, unit));

    let mut load_metrics = Vec::new();
    let load = UTILIZATION.map(|(label, color, read)| {
        let tint = Color::from_argb_encoded(0xff000000 | color);
        let values = readings(samples, read);
        load_metrics.push(HistoryMetric { label: ss(label), tint, range: ss(range(bounds(&values), 0, "%")) });
        (tint, values)
    });
    ui.set_history_load_metrics(ModelRc::new(VecModel::from(load_metrics)));
    ui.set_history_load(chart(history.now_ms, window, load, 0.0, 25.0, "%"));

    let speeds = readings(samples, |sample| sample.rpm.get(channel).copied().map(f32::from));
    let rpm_bounds = bounds(&speeds);
    let peak = rpm_bounds.map_or(0.0, |(_, max)| max);
    let step = (peak / 1000.0).ceil().max(1.0) * 250.0;
    let tint = Color::from_rgb_u8(0x3d, 0xdc, 0x97);
    ui.set_history_rpm_range(ss(range(rpm_bounds, 0, "")));
    ui.set_history_rpm(chart(history.now_ms, window, [(tint, speeds)], 0.0, step, ""));
    ui.set_history_time_ticks(strings((0..=5).map(|i| {
        let minutes = window / 60_000 * (5 - i) / 5;
        match i {
            0 => format!("{minutes} min ago"),
            5 => "Now".into(),
            _ => format!("{minutes} min"),
        }
    })));
    let markers = history
        .events
        .iter()
        .filter_map(|event| {
            let position = event_position(event, history.now_ms, window)?;
            Some(HistoryMarker { position, tint: event_color(&event.kind) })
        })
        .collect::<Vec<_>>();
    ui.set_history_markers(ModelRc::new(VecModel::from(markers)));
    sync_readout(ui, history, channel, fahrenheit);
}

pub fn sync_readout(ui: &AppWindow, history: &CoolingHistory, channel: &str, fahrenheit: bool) {
    let window = window_ms(ui);
    let samples = visible_samples(history, window);
    let cursor = ui.get_history_cursor();
    let event = (cursor >= 0.0)
        .then(|| {
            history
                .events
                .iter()
                .filter_map(|event| Some((event, (event_position(event, history.now_ms, window)? - cursor).abs())))
                .filter(|&(_, distance)| distance <= 0.012)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(event, _)| event)
        })
        .flatten();
    let sample = if cursor < 0.0 {
        samples.last()
    } else {
        let age = ((1.0 - cursor) * window as f32).round() as u64;
        let target = event.map_or_else(|| history.now_ms.saturating_sub(age), |event| event.at_ms);
        nearest_sample(samples, target)
    };
    let mut caption = match (cursor < 0.0, event.map(|event| event.at_ms).or_else(|| sample.map(|s| s.at_ms))) {
        (true, _) => "Latest sample".into(),
        (false, None) => "No sample at this time".into(),
        (false, Some(at_ms)) => {
            let age = history.now_ms.saturating_sub(at_ms) / 1000;
            format!("{}m {:02}s ago", age / 60, age % 60)
        }
    };
    if let Some(event) = event {
        let _ = write!(caption, " · {}", event_description(&event.kind, fahrenheit));
    }
    let unit = if fahrenheit { "°F" } else { "°C" };
    ui.set_history_moment(ss(caption));
    ui.set_history_temp_values(strings(selected_temperatures(ui.get_history_sensor()).map(|(_, _, read)| {
        temperature(sample.and_then(read), fahrenheit).map_or_else(|| "—".into(), |v| format!("{v:.1}{unit}"))
    })));
    ui.set_history_load_values(strings(
        UTILIZATION.map(|(_, _, read)| sample.and_then(read).map_or_else(|| "—".into(), |v| format!("{v:.0}%"))),
    ));
    let rpm = sample.and_then(|sample| sample.rpm.get(channel));
    ui.set_history_rpm_value(ss(rpm.map_or_else(|| "—".into(), |rpm| format!("{rpm} RPM"))));
}

fn nearest_sample(samples: &[CoolingSample], target: u64) -> Option<&CoolingSample> {
    let next = samples.partition_point(|sample| sample.at_ms < target);
    let before = next.checked_sub(1).and_then(|i| samples.get(i));
    [before, samples.get(next)]
        .into_iter()
        .flatten()
        .min_by_key(|sample| sample.at_ms.abs_diff(target))
        .filter(|sample| sample.at_ms.abs_diff(target) <= COOLING_SAMPLE_MS)
}

type Readings = Vec<(u64, Option<f32>)>;

fn readings(samples: &[CoolingSample], read: impl Fn(&CoolingSample) -> Option<f32>) -> Readings {
    samples.iter().map(|sample| (sample.at_ms, read(sample))).collect()
}

fn bounds(values: &Readings) -> Option<(f32, f32)> {
    let mut values = values.iter().filter_map(|&(_, value)| value);
    let first = values.next()?;
    Some(values.fold((first, first), |(low, high), value| (low.min(value), high.max(value))))
}

fn range(bounds: Option<(f32, f32)>, precision: usize, unit: &str) -> String {
    bounds.map_or_else(String::new, |(min, max)| format!("Min {min:.precision$}{unit}  ·  Max {max:.precision$}{unit}"))
}

fn chart(
    now: u64,
    window: u64,
    series: impl IntoIterator<Item = (Color, Readings)>,
    bottom: f32,
    step: f32,
    unit: &str,
) -> HistoryChartData {
    let top = bottom + step * 4.0;
    let series = series
        .into_iter()
        .filter_map(|(tint, values)| {
            let path = trace(now, window, &values, bottom, top);
            (!path.is_empty()).then(|| HistorySeries { tint, path: ss(path) })
        })
        .collect::<Vec<_>>();
    let ticks = if series.is_empty() {
        ModelRc::default()
    } else {
        strings((0..=4).map(|tick| format!("{:.0}{unit}", top - step * tick as f32)))
    };
    HistoryChartData { series: ModelRc::new(VecModel::from(series)), ticks }
}

fn trace(now: u64, window: u64, values: &[(u64, Option<f32>)], bottom: f32, top: f32) -> String {
    let mut path = String::new();
    let mut previous = None;
    for &(time, value) in values {
        let Some((age, value)) = now.checked_sub(time).zip(value).filter(|&(age, _)| age <= window) else {
            previous = None;
            continue;
        };
        let x = 1000.0 * (1.0 - age as f32 / window as f32);
        let y = 1000.0 * (1.0 - (value - bottom) / (top - bottom));
        if previous.is_some_and(|last| time - last <= COOLING_SAMPLE_MS * 3) {
            let _ = write!(path, " L {x:.2} {y:.2}");
        } else {
            // A short stroke also makes a single reading visible.
            let dot = if x > 997.0 { x - 3.0 } else { x + 3.0 };
            let _ = write!(path, " M {dot:.2} {y:.2} H {x:.2}");
        }
        previous = Some(time);
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::platform::{WindowAdapter, WindowEvent};
    use slint::{ComponentHandle, Model};

    #[test]
    fn cpu_filter_and_time_range_apply_to_the_charts_and_hover_readout() {
        let window = crate::screenshot::install().unwrap();
        let ui = AppWindow::new().unwrap();
        ui.set_page(1);
        ui.set_cooling_tab(1);
        ui.set_connected(true);
        ui.set_channel_title("FAN 1".into());
        ui.set_history_window(0);
        ui.set_history_sensor(2);
        sync(&ui, &CoolingHistory::default(), "fan1", false);
        ui.show().unwrap();
        let sensor_button_rows = || {
            let width = crate::screenshot::WIDTH as usize;
            let mut pixels = vec![slint::Rgb8Pixel::default(); width * crate::screenshot::HEIGHT as usize];
            window.request_redraw();
            window.draw_if_needed(|renderer| {
                renderer.render(&mut pixels, width);
            });
            pixels
                .chunks_exact(width)
                .enumerate()
                .filter(|(y, _)| (118..173).contains(y))
                .filter(|(_, row)| row[490..725].iter().any(|p| [p.r, p.g, p.b] == [0, 200, 255]))
                .map(|(y, _)| y)
                .collect::<Vec<_>>()
        };
        let loading_button_rows = sensor_button_rows();
        assert_eq!(loading_button_rows.len(), 32, "sensor controls should render at normal height while loading");
        let now_ms = COOLING_HISTORY_MS;
        let samples = (0..=900)
            .map(|i| CoolingSample {
                at_ms: i * COOLING_SAMPLE_MS,
                cpu_temp: Some(if i < 750 { 95.0 } else { 45.0 + (i - 750) as f32 / 10.0 }),
                gpu_temp: Some(32.0),
                cpu_load: Some(if i < 750 { 99.0 } else { (i - 750) as f32 / 3.0 }),
                gpu_load: None,
                rpm: [("fan1".into(), 900)].into(),
                ..Default::default()
            })
            .collect();
        let history = CoolingHistory {
            now_ms,
            samples,
            events: vec![CoolingEvent {
                at_ms: now_ms - 150_000,
                kind: CoolingEventKind::ActiveProfileChanged { from: "Quiet".into(), to: "Balanced".into() },
            }],
        };
        sync(&ui, &history, "fan1", false);
        ui.set_history_status("".into());
        assert_eq!(
            sensor_button_rows(),
            loading_button_rows,
            "sensor controls must stay in place when history arrives"
        );
        let metrics = ui.get_history_temp_metrics();
        assert_eq!(metrics.row_count(), 1);
        let cpu = metrics.row_data(0).unwrap();
        assert_eq!(cpu.label.as_str(), "CPU");
        assert_eq!(cpu.range.as_str(), "Min 45.0°C  ·  Max 60.0°C");
        assert_eq!(ui.get_history_temp_values().row_data(0).unwrap().as_str(), "60.0°C");
        assert_eq!(ui.get_history_rpm_value().as_str(), "900 RPM");
        assert_eq!(ui.get_history_load().series.row_count(), 1);
        let cpu_load = ui.get_history_load_metrics().row_data(0).unwrap();
        assert_eq!(cpu_load.range.as_str(), "Min 0%  ·  Max 50%");
        assert_eq!(ui.get_history_load_values().row_data(0).unwrap().as_str(), "50%");
        assert_eq!(ui.get_history_load_values().row_data(1).unwrap().as_str(), "—");
        let marker = ui.get_history_markers().row_data(0).unwrap();
        assert_eq!(marker.position, 0.5);

        ui.on_history_cursor_changed({
            let weak = ui.as_weak();
            move || sync_readout(&weak.unwrap(), &history, "fan1", false)
        });
        let position = slint::LogicalPosition::new(830.0, 300.0);
        ui.window().dispatch_event(WindowEvent::PointerMoved { position });
        slint::platform::update_timers_and_animations();
        window.request_redraw();
        assert!(ui.get_history_cursor() >= 0.0);
        let value = ui.get_history_temp_values().row_data(0).unwrap();
        assert!(ui.get_history_moment().contains("Profile changed from Quiet to Balanced"));
        assert_ne!(value.as_str(), "60.0°C");
        assert_ne!(value.as_str(), "—");
        let load = ui.get_history_load_values().row_data(0).unwrap();
        assert_ne!(load.as_str(), "50%");
        assert!(load.ends_with('%'));
        assert_eq!(ui.get_history_rpm_value().as_str(), "900 RPM");
    }

    #[test]
    fn trace_skips_expired_points_and_breaks_at_missing_readings_and_sleep() {
        let now = COOLING_HISTORY_MS + 1000;
        let values = [
            (0, Some(99.0)),
            (1000, Some(25.0)),
            (3000, Some(50.0)),
            (5000, None),
            (7000, Some(25.0)),
            (now, Some(50.0)),
        ];
        let path = trace(now, COOLING_HISTORY_MS, &values, 0.0, 100.0);
        assert_eq!(path.matches('M').count(), 3);
        assert_eq!(path.matches('L').count(), 1);
        assert!(path.starts_with(" M 3.00 750.00 H 0.00"));
        assert!(path.ends_with(" M 997.00 500.00 H 1000.00"));
    }

    #[test]
    fn cursor_chooses_nearest_sample_without_bridging_gaps() {
        let samples = [1000, 3000, 20000].map(|at_ms| CoolingSample { at_ms, ..Default::default() });
        assert_eq!(nearest_sample(&samples, 2400).unwrap().at_ms, 3000);
        assert_eq!(nearest_sample(&samples, 10000).map(|s| s.at_ms), None);
        assert_eq!(nearest_sample(&samples, 21000).unwrap().at_ms, 20000);
    }
}
