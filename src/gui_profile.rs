//! Manual E12 observation only: never drives UI callbacks or Windows input.
//! The normal build excludes this module and its files/counters entirely.
use crate::diagnostics_windows as windows;

use crate::*;
use std::{
    cell::Cell,
    fs::File,
    io::{BufWriter, Write},
};

const MAX_SAMPLES: usize = 20_000;

struct Samples {
    csv: BufWriter<File>,
    gaps: Vec<f64>,
    error: Option<String>,
    started: Instant,
}

pub(super) struct Run {
    timer: Timer,
    data: Rc<RefCell<Samples>>,
    output: PathBuf,
}

impl Run {
    pub fn finish(self) -> Result<(), Box<dyn std::error::Error>> {
        self.timer.stop();
        let mut data = self.data.borrow_mut();
        data.csv.flush()?;
        if let Some(error) = &data.error {
            return Err(error.clone().into());
        }
        let mut gaps = data.gaps.clone();
        gaps.sort_by(f64::total_cmp);
        let percentile = |n: usize| {
            gaps.get((gaps.len() * n).div_ceil(100).saturating_sub(1))
                .copied()
                .unwrap_or_default()
        };
        let mut summary = File::options()
            .write(true)
            .create_new(true)
            .open(self.output.with_file_name("ui-profile-summary.txt"))?;
        writeln!(
            summary,
            "samples={}\nelapsed_ms={:.3}\np50_gap_ms={:.3}\np95_gap_ms={:.3}\nmax_gap_ms={:.3}\ngaps_over_100ms={}\nsample_cap_reached={}\nresult=ok",
            gaps.len(),
            data.started.elapsed().as_secs_f64() * 1000.0,
            percentile(50),
            percentile(95),
            gaps.last().copied().unwrap_or_default(),
            gaps.iter().filter(|gap| **gap > 100.0).count(),
            gaps.len() == MAX_SAMPLES
        )?;
        Ok(())
    }
}

pub(super) fn start(
    ui: &AppWindow,
    state: Rc<RefCell<TabManager>>,
    frames: Rc<Cell<u64>>,
    reports_frames: bool,
) -> Result<Run, Box<dyn std::error::Error>> {
    if !reports_frames {
        return Err("GUI profile requires AfterRendering notifications".into());
    }
    let output = std::env::current_exe()?.with_file_name("ui-profile.csv");
    let mut csv = BufWriter::new(File::options().write(true).create_new(true).open(&output)?);
    writeln!(
        csv,
        "elapsed_ms,gap_ms,tabs,page,zoom,rgba_bytes,selection_bytes,inactive_rgba_bytes,inactive_selection_bytes,hits,search_running,scanned,private_bytes,working_set_bytes,peak_working_set_bytes,handles,gpu_dedicated_bytes,gpu_shared_bytes,memory_age_ms,frames,profiler_work_ms,rust_live_bytes,rust_peak_bytes,rust_live_blocks,worker_documents,worker_text_bytes,worker_jobs,thumbnail_bytes,inactive_thumbnail_bytes,thumbnail_pending,review_records,review_visible,review_filtered,review_selected,review_selection_visible,review_key_bytes,review_ui_rows,review_panel_open,scale_factor,window_width,window_height,viewer_width,viewer_height,navigation_width,inspector_width,inspector_body_height,inspector_scroll_limit,inspector_scroll,compact,initial_monitor_width,initial_monitor_height"
    )?;
    let started = Instant::now();
    let data = Rc::new(RefCell::new(Samples {
        csv,
        gaps: Vec::new(),
        error: None,
        started,
    }));
    let samples = Rc::clone(&data);
    let sampler = windows::Sampler::new();
    let mut memory = sampler.sample()?;
    let mut memory_at = Instant::now();
    let mut previous = started;
    let mut initial_monitor = None;
    let weak = ui.as_weak();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(33), move || {
        let before = Instant::now();
        let gap = before.duration_since(previous).as_secs_f64() * 1000.0;
        previous = before;
        let mut data = samples.borrow_mut();
        if data.error.is_some() || data.gaps.len() == MAX_SAMPLES {
            return;
        }
        if memory_at.elapsed() >= Duration::from_secs(1) {
            match sampler.sample() {
                Ok(value) => {
                    memory = value;
                    memory_at = Instant::now();
                }
                Err(error) => {
                    data.error = Some(error.to_string());
                    return;
                }
            }
        }
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if initial_monitor.is_none() {
            initial_monitor = ui.window().with_winit_window(|native| {
                native.current_monitor().map(|monitor| monitor.size())
            }).flatten();
        }
        let mut tabs = state.borrow_mut();
        let active = tabs.active().map(|s| s.generation);
        let (page, zoom, hits, running, scanned) = tabs.active().map_or(
            (0, 100, 0, false, 0),
            |s| (s.current_page, s.zoom_percent, s.search.hits.len(), s.search.running, s.search.scanned),
        );
        let (review_records, review_visible, review_filtered, review_selected, review_selection_visible, review_key_bytes, review_panel_open) = tabs.active().map_or(
            (0,0,false,-1,false,0,false), |s| {
                let i = &s.inspector;
                (i.scan.records.len(), i.review.visible.len(), i.review.is_filtered(), i.selected.map_or(-1, |id| id as i64),
                    i.visible_selection().is_some(), i.review.key_bytes(), i.open && i.comments && s.format == Some(DocumentFormat::Pdf))
            });
        let review_ui_rows = ui.get_comment_rows().row_count();
        let (mut rgba, mut selection, mut inactive_rgba, mut inactive_selection) = (0, 0, 0, 0);
        let (mut thumbnail_bytes, mut inactive_thumbnail_bytes, mut thumbnail_pending) = (0,0,0);
        for session in tabs.sessions_mut() {
            rgba += session.cache.bytes();
            selection += session.selection.cache_bytes();
            thumbnail_bytes += session.thumbnails.bytes();
            thumbnail_pending += usize::from(session.thumbnails.is_pending());
            if Some(session.generation) != active {
                inactive_rgba += session.cache.bytes();
                inactive_selection += session.selection.cache_bytes();
                inactive_thumbnail_bytes += session.thumbnails.bytes();
            }
        }
        data.gaps.push(gap);
        let rust = crate::memory_profile::snapshot();
        let written = writeln!(data.csv, "{:.3},{gap:.3},{},{page},{zoom},{rgba},{selection},{inactive_rgba},{inactive_selection},{hits},{running},{scanned},{},{},{},{},{},{},{:.3},{},{:.3},{},{},{},{},{},{},{thumbnail_bytes},{inactive_thumbnail_bytes},{thumbnail_pending},{review_records},{review_visible},{review_filtered},{review_selected},{review_selection_visible},{review_key_bytes},{review_ui_rows},{review_panel_open},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            before.duration_since(started).as_secs_f64() * 1000.0, ui.get_tabs().row_count(), memory.private, memory.working_set, memory.peak_working_set, memory.handles,
            memory.dedicated.map(|v| v.to_string()).unwrap_or_default(), memory.shared.map(|v| v.to_string()).unwrap_or_default(),
            memory_at.elapsed().as_secs_f64() * 1000.0, frames.get(), before.elapsed().as_secs_f64() * 1000.0,
            rust.rust_live_bytes, rust.rust_peak_bytes, rust.rust_live_blocks,
            rust.worker_documents, rust.worker_text_bytes, rust.worker_jobs,
            ui.window().scale_factor(), ui.get_layout_width(), ui.get_layout_height(),
            ui.get_viewer_width(), ui.get_viewer_height(), ui.get_navigation_width(),
            ui.get_inspector_width(), ui.get_inspector_body_height(),
            ui.get_inspector_scroll_limit(), -ui.get_inspector_scroll_y(), ui.get_compact(),
            initial_monitor.map_or(0, |size| size.width), initial_monitor.map_or(0, |size| size.height));
        if let Err(error) = written {
            data.error = Some(error.to_string());
        }
        if data.gaps.len().is_multiple_of(30)
            && let Err(error) = data.csv.flush()
        {
            data.error = Some(error.to_string());
        }
    });
    Ok(Run {
        timer,
        data,
        output,
    })
}
