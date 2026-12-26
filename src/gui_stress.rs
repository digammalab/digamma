//! Opt-in integration probe: production callbacks, worker, Slint models and GPU.
//! Compiled only with `--features gui-stress`; never enabled in the normal build.
use crate::diagnostics_windows as windows;

use super::*;
use std::{
    cell::Cell,
    collections::VecDeque,
    fs::File,
    io::{BufWriter, Write},
};

struct Config {
    cycles: usize,
    dwell: Duration,
    output: PathBuf,
    paths: Vec<PathBuf>,
}

impl Config {
    fn load() -> Result<Self, Box<dyn std::error::Error>> {
        let config = std::env::args_os()
            .nth(1)
            .map(PathBuf::from)
            .unwrap_or(std::env::current_exe()?.with_file_name("gui-stress.conf"));
        let base = config.parent().ok_or("Config has no parent directory")?;
        let resolve = |value: &str| {
            let path = PathBuf::from(value);
            if path.is_absolute() {
                path
            } else {
                base.join(path)
            }
        };
        let mut cycles = None;
        let mut dwell_ms = None;
        let mut output = None;
        let mut paths = Vec::new();
        for line in std::fs::read_to_string(&config)?.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line
                .split_once('=')
                .ok_or("Expected key=value in GUI stress config")?;
            match key.trim() {
                "cycles" if cycles.is_none() => cycles = Some(value.trim().parse::<usize>()?),
                "dwell_ms" if dwell_ms.is_none() => dwell_ms = Some(value.trim().parse::<u64>()?),
                "output" if output.is_none() => output = Some(resolve(value.trim())),
                "document" => paths.push(resolve(value.trim()).canonicalize()?),
                _ => return Err(format!("Unknown or duplicate config key: {key}").into()),
            }
        }
        let cycles = cycles.ok_or("Missing cycles")?;
        let dwell_ms = dwell_ms.ok_or("Missing dwell_ms")?;
        if !(1..=10000).contains(&cycles) || !(50..=10000).contains(&dwell_ms) || paths.is_empty() {
            return Err("Require 1..10000 cycles, 50..10000 dwell_ms and documents".into());
        }
        let mut distinct = std::collections::HashSet::new();
        if paths
            .iter()
            .any(|path| !is_document_path(path) || !distinct.insert(path.clone()))
        {
            return Err("Documents must be distinct PDF/DjVu paths".into());
        }
        Ok(Self {
            cycles,
            dwell: Duration::from_millis(dwell_ms),
            output: output.ok_or("Missing output")?,
            paths,
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum Action {
    Open(usize),
    Select(usize),
    Middle,
    Last,
    Zoom,
    Fit,
    CloseInactive,
    CloseActive,
    Closed,
}

#[derive(Clone)]
struct Saved {
    generation: u64,
    count: usize,
    page: usize,
    zoom: i32,
    mode: ZoomMode,
    top: f32,
}

type Outcome = Rc<RefCell<Option<Result<(), String>>>>;

pub(super) struct Run {
    timer: Timer,
    outcome: Outcome,
}

impl Run {
    pub fn finish(self) -> Result<(), Box<dyn std::error::Error>> {
        self.timer.stop();
        self.outcome
            .borrow_mut()
            .take()
            .ok_or("GUI stress interrupted before completion")?
            .map_err(Into::into)
    }
}

struct Probe {
    config: Config,
    state: Rc<RefCell<TabManager>>,
    sender: mpsc::Sender<WorkerRequest>,
    viewport: Arc<RenderViewport>,
    frames: Rc<Cell<u64>>,
    graphics: Rc<RefCell<String>>,
    sampler: windows::Sampler,
    csv: BufWriter<File>,
    log: File,
    started: Instant,
    phase_started: Instant,
    cycle: usize,
    saved: Vec<Saved>,
    actions: VecDeque<Action>,
    current: Option<Action>,
    frame_gate: Option<u64>,
    expected_page: Option<usize>,
    barrier: Option<mpsc::Receiver<()>>,
    barrier_done: bool,
    idle_started: Option<Instant>,
    idle_samples: usize,
}

impl Probe {
    fn begin_cycle(&mut self) {
        self.cycle += 1;
        self.saved.clear();
        let n = self.config.paths.len();
        self.actions.extend((0..n).map(Action::Open));
        for index in 0..n {
            self.actions.extend([
                Action::Select(index),
                Action::Middle,
                Action::Fit,
                Action::Zoom,
                Action::Last,
            ]);
        }
        self.actions.extend((0..n).rev().map(Action::Select));
        if n > 1 {
            self.actions.push_back(Action::CloseInactive);
        }
        self.actions.extend(std::iter::repeat_n(
            Action::CloseActive,
            if n > 1 { n - 1 } else { n },
        ));
        self.actions.push_back(Action::Closed);
    }

    fn issue(&mut self, ui: &AppWindow, action: Action) -> Result<(), String> {
        self.current = Some(action);
        self.phase_started = Instant::now();
        self.frame_gate = None;
        self.expected_page = None;
        match action {
            Action::Open(index) => open_path(
                ui,
                &self.state,
                &self.sender,
                &self.viewport,
                self.config.paths[index].clone(),
            ),
            Action::Select(index) => {
                ui.invoke_select_tab(index as i32);
                self.expected_page = Some(self.saved[index].page);
            }
            Action::Middle | Action::Last => {
                let tabs = self.state.borrow();
                let session = tabs.active().ok_or("No active session")?;
                let page = if matches!(action, Action::Middle) {
                    session.count.div_ceil(2)
                } else {
                    session.count
                };
                self.expected_page = Some(page);
                drop(tabs);
                ui.invoke_go_to_page(page.to_string().into());
            }
            Action::Zoom => ui.invoke_change_zoom(1),
            Action::Fit => ui.invoke_fit_zoom(ZoomMode::FitPage),
            Action::CloseInactive => {
                let active = self.state.borrow().active_index().ok_or("No active tab")?;
                let count = ui.get_tabs().row_count();
                if count < 2 {
                    return Err("Inactive close requires two tabs".into());
                }
                ui.invoke_close_tab(((active + 1) % count) as i32);
            }
            Action::CloseActive => ui.invoke_close_file(),
            Action::Closed => {
                let (tx, rx) = mpsc::channel();
                self.sender
                    .send(WorkerRequest::Barrier(tx))
                    .map_err(|e| e.to_string())?;
                self.barrier = Some(rx);
                self.barrier_done = false;
            }
        }
        Ok(())
    }

    fn ready(&mut self, ui: &AppWindow) -> Result<bool, String> {
        let action = self.current.ok_or("No current action")?;
        let tabs = self.state.borrow();
        if let Some(session) = tabs.active() {
            if let Some(error) = &session.open_error {
                return Err(error.clone());
            }
            if session.count == 0
                || session.jump_to.is_some()
                || session.restore_scroll
                || session.visible.is_empty()
                || session
                    .visible
                    .clone()
                    .any(|i| !session.pages.row_data(i).is_some_and(|row| row.loaded))
            {
                return Ok(false);
            }
            if let Some(page) = self.expected_page
                && (session.current_page != page || ui.get_current_page() as usize != page)
            {
                return Ok(false);
            }
            if ui.get_page_count() as usize != session.count
                || !ui.get_has_document()
                || ui.get_busy()
            {
                return Err("UI document state disagrees with session".into());
            }
            if let Action::Select(index) = action {
                let saved = &self.saved[index];
                if saved.generation != session.generation
                    || saved.zoom != session.zoom_percent
                    || saved.mode != session.zoom_mode
                    || (saved.top - session.scroll_top).abs() > 1.0
                {
                    return Err(format!("Tab {index} did not restore page/zoom/position"));
                }
            }
            if matches!(action, Action::Zoom)
                && (session.zoom_mode != ZoomMode::Manual || ui.get_zoom_percent() != 125)
            {
                return Err("Manual zoom was not restored to 125%".into());
            }
            if matches!(action, Action::Fit) && session.zoom_mode != ZoomMode::FitPage {
                return Err("FitPage callback failed".into());
            }
        } else if !matches!(action, Action::CloseActive | Action::Closed) {
            return Err("Unexpected empty view".into());
        }
        if matches!(action, Action::Closed) {
            if tabs.active().is_some()
                || ui.get_tabs().row_count() != 0
                || ui.get_pages().row_count() != 0
                || ui.get_has_document()
                || ui.get_visible_count() != 0
            {
                return Err("Closed view retained document model".into());
            }
            if !self.barrier_done {
                match self.barrier.as_ref().ok_or("No worker barrier")?.try_recv() {
                    Ok(()) => self.barrier_done = true,
                    Err(mpsc::TryRecvError::Empty) => return Ok(false),
                    Err(e) => return Err(e.to_string()),
                }
            }
            for path in &self.config.paths {
                use std::os::windows::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(path)
                    .map_err(|e| format!("File retained after close: {}: {e}", path.display()))?;
            }
        }
        Ok(true)
    }

    fn record(&mut self, ui: &AppWindow, phase: &str) -> Result<(), String> {
        let counters = self.sampler.sample().map_err(|e| e.to_string())?;
        let mut tabs = self.state.borrow_mut();
        let active = tabs.active().map(|s| s.generation);
        let mut bytes = 0;
        let mut parked = 0;
        for saved in &self.saved {
            if let Some(session) = tabs.session_mut(saved.generation) {
                if Some(saved.generation) != active {
                    parked += session.cache.bytes();
                    if parked > crate::raster_cache::BUDGET_BYTES {
                        return Err("Background raster cache over budget".into());
                    }
                }
                bytes += session.cache.bytes();
            }
        }
        if phase == "Open" {
            bytes = tabs.active().map_or(0, |s| s.cache.bytes());
        }
        writeln!(
            self.csv,
            "{},{phase},{:.3},{},{},{},{},{},{},{},{},{},{bytes}",
            self.cycle,
            self.started.elapsed().as_secs_f64() * 1000.0,
            counters.working_set,
            counters.peak_working_set,
            counters.private,
            counters.handles,
            counters
                .dedicated
                .map(|v| v.to_string())
                .unwrap_or_default(),
            counters.shared.map(|v| v.to_string()).unwrap_or_default(),
            self.frames.get(),
            ui.get_tabs().row_count(),
            ui.get_current_page()
        )
        .and_then(|_| self.csv.flush())
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn tick(&mut self, ui: &AppWindow) -> Result<bool, String> {
        if let Some(started) = self.idle_started {
            let thresholds = [1, 5, 15, 30];
            if started.elapsed() >= Duration::from_secs(thresholds[self.idle_samples]) {
                self.record(ui, &format!("idle_{}s", thresholds[self.idle_samples]))?;
                self.idle_samples += 1;
                if self.idle_samples == thresholds.len() {
                    return Ok(true);
                }
            }
            ui.window().request_redraw();
            return Ok(false);
        }
        if self.phase_started.elapsed() > Duration::from_secs(30) {
            return Err(format!(
                "Timeout in cycle {} action {:?}; status={}",
                self.cycle,
                self.current,
                ui.get_status_text()
            ));
        }
        if self.cycle == 0 {
            if self.frames.get() == 0 || self.started.elapsed() < Duration::from_secs(2) {
                return Ok(false);
            }
            ui.window()
                .with_winit_window(|window| window.set_title("Paperflow — проверка интерфейса"));
            writeln!(
                self.log,
                "graphics={}; pid={}; cycles={}; dwell_ms={}",
                self.graphics.borrow(),
                std::process::id(),
                self.config.cycles,
                self.config.dwell.as_millis()
            )
            .map_err(|e| e.to_string())?;
            self.record(ui, "empty")?;
            self.begin_cycle();
        }
        if self.current.is_none() {
            let action = self
                .actions
                .pop_front()
                .ok_or("Action sequence unexpectedly empty")?;
            self.issue(ui, action)?;
            return Ok(false);
        }
        if !self.ready(ui)? {
            self.frame_gate = None;
            return Ok(false);
        }
        let Some(gate) = self.frame_gate else {
            self.frame_gate = Some(self.frames.get());
            ui.window().request_redraw();
            return Ok(false);
        };
        if self.frames.get() <= gate || self.phase_started.elapsed() < self.config.dwell {
            return Ok(false);
        }
        let action = self.current.take().ok_or("Missing action")?;
        let label = match action {
            Action::Open(_) => "Open",
            Action::Select(_) => "Select",
            Action::Middle => "Middle",
            Action::Last => "Last",
            Action::Zoom => "Zoom",
            Action::Fit => "Fit",
            Action::CloseInactive => "CloseInactive",
            Action::CloseActive => "CloseActive",
            Action::Closed => "closed",
        };
        self.record(ui, label)?;
        if let Some(session) = self.state.borrow().active() {
            let saved = Saved {
                generation: session.generation,
                count: session.count,
                page: session.current_page,
                zoom: session.zoom_percent,
                mode: session.zoom_mode,
                top: session.scroll_top,
            };
            if let Action::Open(index) = action {
                if index != self.saved.len() {
                    return Err("Unexpected document order".into());
                }
                writeln!(
                    self.log,
                    "cycle={} opened={} pages={}",
                    self.cycle,
                    self.config.paths[index].display(),
                    saved.count
                )
                .map_err(|e| e.to_string())?;
                self.saved.push(saved);
            } else if let Some(index) = self
                .saved
                .iter()
                .position(|s| s.generation == saved.generation)
            {
                self.saved[index] = saved;
            }
        }
        if matches!(action, Action::Closed) {
            writeln!(
                self.log,
                "cycle={} closed; files_released=true; frames={}",
                self.cycle,
                self.frames.get()
            )
            .map_err(|e| e.to_string())?;
            if self.cycle == self.config.cycles {
                self.idle_started = Some(Instant::now());
                return Ok(false);
            }
            self.begin_cycle();
        }
        Ok(false)
    }
}

pub(super) fn start(
    ui: &AppWindow,
    state: Rc<RefCell<TabManager>>,
    sender: mpsc::Sender<WorkerRequest>,
    viewport: Arc<RenderViewport>,
    frames: Rc<Cell<u64>>,
    graphics: Rc<RefCell<String>>,
    reports_frames: bool,
) -> Result<Run, Box<dyn std::error::Error>> {
    if !reports_frames {
        return Err("GUI stress requires AfterRendering notifications".into());
    }
    let config = Config::load()?;
    let csv = File::options()
        .write(true)
        .create_new(true)
        .open(&config.output)?;
    let log = File::options()
        .write(true)
        .create_new(true)
        .open(config.output.with_extension("log"))?;
    let mut probe = Probe {
        config,
        state,
        sender,
        viewport,
        frames,
        graphics,
        sampler: windows::Sampler::new(),
        csv: BufWriter::new(csv),
        log,
        started: Instant::now(),
        phase_started: Instant::now(),
        cycle: 0,
        saved: Vec::new(),
        actions: VecDeque::new(),
        current: None,
        frame_gate: None,
        expected_page: None,
        barrier: None,
        barrier_done: false,
        idle_started: None,
        idle_samples: 0,
    };
    writeln!(
        probe.csv,
        "cycle,phase,elapsed_ms,working_set_bytes,peak_working_set_bytes,private_bytes,handles,gpu_dedicated_bytes,gpu_shared_bytes,frame_count,tabs,current_page,rgba_cache_bytes"
    )?;
    let outcome = Rc::new(RefCell::new(None));
    let result = Rc::clone(&outcome);
    let weak = ui.as_weak();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(33), move || {
        if result.borrow().is_some() {
            return;
        }
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let finished = match probe.tick(&ui) {
            Ok(false) => return,
            Ok(true) => Ok(()),
            Err(error) => Err(error),
        };
        let _ = writeln!(probe.log, "result={finished:?}");
        let _ = probe.csv.flush();
        *result.borrow_mut() = Some(finished);
        let _ = slint::quit_event_loop();
    });
    Ok(Run { timer, outcome })
}
