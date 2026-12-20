use eframe::egui;
use std::{env, fs, path::{Path, PathBuf}, process::{Child, Command, Stdio}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}, io::{Read, Write}, sync::{mpsc, Arc, Mutex, atomic::{AtomicBool, AtomicU32, Ordering}}, thread};

#[derive(PartialEq, Clone, Copy)]
enum Mode { Screen, Region, Camera, Audio }

struct App {
    mode: Mode, sources: Vec<String>, desktop: usize, mic: usize,
    desktop_on: bool, mic_on: bool, denoise: bool, desktop_volume: f32, mic_volume: f32,
    child: Option<Child>, capture_child: Option<Child>, started: Option<Instant>, output: Option<PathBuf>,
    status: String, directory: PathBuf, stream: bool, url: String, key: String,
    paused: Option<Instant>, paused_total: Duration,
    preview: Option<Preview>, preview_retiring: Option<thread::JoinHandle<()>>, replay_retiring: Option<thread::JoinHandle<()>>, preview_texture: Option<egui::TextureHandle>, preview_error: String,
    meters: [Option<Meter>; 2], retired_meters: [Option<thread::JoinHandle<()>>; 2], meter_names: [String; 2],
    replay: Option<Replay>, replay_seconds: usize, replay_result: Arc<Mutex<Option<String>>>,
    update_available: Arc<AtomicBool>, update_result: Arc<Mutex<Option<String>>>, updating: bool,
    update_job: Option<thread::JoinHandle<()>>,
    start_task: Option<mpsc::Receiver<Result<RecordingStart, String>>>,
    replay_task: Option<mpsc::Receiver<Result<Replay, String>>>,
    preview_task: Option<mpsc::Receiver<Result<Preview, String>>>,
    devices_task: Option<mpsc::Receiver<Vec<String>>>, shutdown: Arc<AtomicBool>,
    start_worker: Option<thread::JoinHandle<()>>, replay_worker: Option<thread::JoinHandle<()>>,
    preview_worker: Option<thread::JoinHandle<()>>, devices_worker: Option<thread::JoinHandle<()>>,
    source_dir: PathBuf,
    update_stop: Arc<AtomicBool>, update_cancel: Arc<AtomicBool>, update_thread: Option<thread::JoinHandle<()>>,
    preview_enabled: bool, meters_enabled: bool, wayland_preview_running: Arc<AtomicBool>,
    gallery_before: Option<PathBuf>, gallery: Vec<PathBuf>, gallery_truncated: bool, gallery_task: Option<mpsc::Receiver<(Vec<PathBuf>, bool)>>, gallery_refresh: Instant,
    size_refresh: Instant, size_task: Option<mpsc::Receiver<u64>>, output_size: u64,
    studio_children: Vec<Child>, studio_poll: Instant,
    replay_saving: Arc<AtomicBool>, finalizer: Option<thread::JoinHandle<()>>, force_finalize: Arc<AtomicBool>, forced_finalization: Arc<AtomicBool>,
}

fn home() -> PathBuf { env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")) }
fn sources_with_cancel(cancel: &AtomicBool) -> Vec<String> {
    command_output(Command::new("pactl").args(["list", "sources", "short"]), cancel, Duration::from_secs(10)).ok()
        .filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).lines().take(512)
            .filter_map(|line| line.split('\t').nth(1).map(str::to_owned)).collect()).unwrap_or_default()
}
fn exists(command: &str) -> bool { Command::new("sh").args(["-c", "command -v \"$1\" >/dev/null 2>&1", "sh", command]).status().map(|s| s.success()).unwrap_or(false) }
fn encoder(cancel: &AtomicBool) -> &'static str {
    // A render node and an installed encoder are necessary but do not guarantee a working driver.
    if Path::new("/dev/dri/renderD128").exists() && command_output(Command::new("ffmpeg").args(["-hide_banner", "-encoders"]), cancel, Duration::from_secs(10)).map(|o| String::from_utf8_lossy(&o.stdout).contains("h264_vaapi")).unwrap_or(false) { "h264_vaapi" } else { "libx264" }
}
struct RecordingRequest {
    mode: Mode, sources: Vec<String>, desktop: usize, mic: usize, desktop_on: bool, mic_on: bool,
    denoise: bool, desktop_volume: f32, mic_volume: f32, directory: PathBuf, stream: bool, url: String, key: String,
    cancel: Arc<AtomicBool>,
}
struct RecordingStart { child: Option<Child>, capture: Option<Child>, output: Option<PathBuf> }
impl Drop for RecordingStart { fn drop(&mut self) {
    if let Some(child) = &mut self.child { terminate(child); }
    if let Some(child) = &mut self.capture { terminate(child); }
} }
impl RecordingRequest {
    fn launch(&self) -> Result<RecordingStart, String> {
        if !exists("ffmpeg") { return Err("Не найден ffmpeg. Установите ffmpeg и повторите попытку.".into()); }
        fs::create_dir_all(&self.directory).map_err(|e| format!("Не удалось создать папку: {e}"))?;
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let output = self.directory.join(format!("Запись-{timestamp}.{}", if self.mode == Mode::Audio { "mka" } else { "mkv" }));
        let mut child = None; let mut capture_child = None;
        let wayland = env::var_os("WAYLAND_DISPLAY").is_some();
        if self.mode != Mode::Audio && wayland {
            if self.mode != Mode::Screen || self.stream {
                return Err("В Wayland поддерживается только запись всего экрана без трансляции.".into());
            }
            let desktop = if self.desktop_on { Some((self.sources.get(self.desktop).ok_or("Источник системного звука не найден")?.as_str(), self.desktop_volume, false)) } else { None };
            let mic = if self.mic_on { Some((self.sources.get(self.mic).ok_or("Источник микрофона не найден")?.as_str(), self.mic_volume, self.denoise)) } else { None };
            let (capture, encoder) = start_wayland_recording(&output, desktop, mic, &self.directory, &self.cancel)?;
            capture_child = Some(capture);
            child = Some(encoder);
        } else {
            let mut cmd = Command::new("ffmpeg");
            cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
            let mut inputs = 0;
            if self.mode != Mode::Audio {
                let display = env::var("DISPLAY").map_err(|_| "Не найден DISPLAY для X11".to_owned())?;
                cmd.args(["-f", "x11grab", "-framerate", "60"]);
                if self.mode == Mode::Region {
                    // slop returns an X11 geometry that x11grab can consume.
                    let selection = command_output(Command::new("slop").args(["-f", "%x %y %w %h"]), &self.cancel, Duration::from_secs(300)).map_err(|_| "Не удалось выбрать область (slop)".to_owned())?;
                    if !selection.status.success() { return Err("Выбор области отменён".into()); }
                    let text = String::from_utf8_lossy(&selection.stdout); let parts: Vec<_> = text.split_whitespace().collect();
                    if parts.len() != 4 || parts.iter().any(|p| p.parse::<u32>().is_err()) { return Err("Не удалось определить область".into()); }
                    cmd.args(["-video_size", &format!("{}x{}", parts[2], parts[3]), "-i", &format!("{}+{},{}", display, parts[0], parts[1])]);
                } else {
                    let info = command_output(Command::new("xrandr").arg("--current"), &self.cancel, Duration::from_secs(10)).map_err(|_| "Для определения размера экрана установите xrandr".to_owned())?;
                    let text = String::from_utf8_lossy(&info.stdout);
                    let words: Vec<_> = text.split_whitespace().collect();
                    let pos = words.iter().position(|w| *w == "current").ok_or("Не удалось определить размер экрана")?;
                    let width = words.get(pos + 1).and_then(|x| x.parse::<u32>().ok()).ok_or("Не удалось определить ширину экрана")?;
                    let height = words.get(pos + 3).and_then(|x| x.trim_end_matches(',').parse::<u32>().ok()).ok_or("Не удалось определить высоту экрана")?;
                    cmd.args(["-video_size", &format!("{width}x{height}"), "-i", &display]);
                }
                inputs += 1;
                if self.mode == Mode::Camera {
                    if !Path::new("/dev/video0").exists() { return Err("Веб-камера /dev/video0 не найдена".into()); }
                    cmd.args(["-f", "v4l2", "-i", "/dev/video0"]); inputs += 1;
                }
            }
            let mut filters = Vec::new(); let mut audio = Vec::new();
            if self.mode == Mode::Camera { filters.push("[1:v]scale=320:-2[cam];[0:v][cam]overlay=W-w-24:H-h-24[v]".to_owned()); }
            for (enabled, index, volume, denoise) in [(self.desktop_on, self.desktop, self.desktop_volume, false), (self.mic_on, self.mic, self.mic_volume, self.denoise)] {
                if enabled {
                    let source = self.sources.get(index).ok_or("Источник звука не найден. Обновите список устройств.")?;
                    cmd.args(["-f", "pulse", "-i", source]);
                    let label = format!("a{}", audio.len());
                    filters.push(format!("[{inputs}:a]{}volume={volume}[{label}]", if denoise { "afftdn," } else { "" })); audio.push(label); inputs += 1;
                }
            }
            if self.mode == Mode::Audio && audio.is_empty() { return Err("Выберите хотя бы один источник звука".into()); }
            if audio.len() > 1 { filters.push(format!("{}amix=inputs={}:normalize=0[aout]", audio.iter().map(|a| format!("[{a}]")).collect::<String>(), audio.len())); }
            if !filters.is_empty() { cmd.args(["-filter_complex", &filters.join(";")]); }
            if self.mode != Mode::Audio {
                cmd.args(["-map", if self.mode == Mode::Camera { "[v]" } else { "0:v" }]);
                if encoder(&self.cancel) == "h264_vaapi" { cmd.args(["-vaapi_device", "/dev/dri/renderD128", "-vf", "format=nv12,hwupload", "-c:v", "h264_vaapi"]); }
                else { cmd.args(["-c:v", "libx264", "-preset", "ultrafast"]); }
            }
            if !audio.is_empty() { cmd.args(["-map", if audio.len() > 1 { "[aout]" } else { "[a0]" }, "-c:a", "aac", "-b:a", "192k"]); }
            if self.stream {
                if self.mode == Mode::Audio { return Err("Стрим только со screen-видео".into()); }
                if !(self.url.starts_with("rtmp://") || self.url.starts_with("rtmps://")) || self.key.is_empty() { return Err("Укажите RTMP-адрес и ключ трансляции".into()); }
                cmd.args(["-f", "flv", &format!("{}/{}", self.url.trim_end_matches('/'), self.key)]);
            } else { cmd.arg(&output); }
            let log = fs::File::create(self.directory.join("nexora-rec.log")).map_err(|e| e.to_string())?;
            child = Some(cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::from(log)).spawn().map_err(|e| format!("Не удалось запустить ffmpeg: {e}"))?);
        }
        let result = RecordingStart { child, capture: capture_child, output: if self.stream { None } else { Some(output) } };
        if self.cancel.load(Ordering::Acquire) { return Err("Запуск отменён".into()); }
        Ok(result)
    }
}
impl Default for App {
    fn default() -> Self {
        let sources = Vec::new(); let desktop = 0; let mic = 0;
        let shutdown = Arc::new(AtomicBool::new(false));
        let (devices_tx, devices_rx) = mpsc::sync_channel(1);
        let cancel = shutdown.clone();
        let devices_worker = Some(thread::spawn(move || { let _ = devices_tx.send(sources_with_cancel(&cancel)); }));
        let (preview_tx, preview_rx) = mpsc::sync_channel(1);
        let cancel = shutdown.clone(); let wayland_preview_running = Arc::new(AtomicBool::new(false)); let gate = wayland_preview_running.clone();
        let preview_worker = Some(thread::spawn(move || { let _ = preview_tx.send(Preview::start(&cancel, gate)); }));
        let source_dir = env::var_os("NEXORAREC_SOURCE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
        let update_available = Arc::new(AtomicBool::new(false));
        let update_stop = Arc::new(AtomicBool::new(false));
        let update_thread = Some(start_update_check(source_dir.clone(), update_available.clone(), update_stop.clone()));
        let preview = None; let preview_error = String::new();
        Self { start_task: None, replay_task: None, preview_task: Some(preview_rx), devices_task: Some(devices_rx), start_worker: None, replay_worker: None, preview_worker, devices_worker, shutdown, update_stop, update_cancel: Arc::new(AtomicBool::new(false)), update_thread, update_job: None, preview_enabled: true, meters_enabled: true, wayland_preview_running,
            gallery_before: None, gallery: Vec::new(), gallery_truncated: false, gallery_task: None, gallery_refresh: Instant::now() - Duration::from_secs(10),
            size_refresh: Instant::now() - Duration::from_secs(1), size_task: None, output_size: 0,
            studio_children: Vec::new(), studio_poll: Instant::now(),
            replay_saving: Arc::new(AtomicBool::new(false)), finalizer: None, force_finalize: Arc::new(AtomicBool::new(false)), forced_finalization: Arc::new(AtomicBool::new(false)),
            preview, preview_retiring: None, replay_retiring: None, preview_texture: None, preview_error, paused: None, paused_total: Duration::ZERO,
            meters: [None, None], retired_meters: [None, None], meter_names: [String::new(), String::new()], replay: None, replay_seconds: 30,
            replay_result: Arc::new(Mutex::new(None)), update_available, update_result: Arc::new(Mutex::new(None)), updating: false, source_dir,
            mode: Mode::Screen, sources, desktop, mic, capture_child: None, desktop_on: true, mic_on: false, denoise: false, desktop_volume: 1., mic_volume: 1., child: None, started: None, output: None, status: "Готово к работе".into(), directory: home().join("Nexora/Media/Recordings"), stream: false, url: String::new(), key: String::new() }
    }
}
impl App {
    fn stop_preview(&mut self) {
        if let Some(preview) = self.preview.take() { self.preview_retiring = Some(thread::spawn(move || drop(preview))); }
        self.preview_texture = None;
    }
    fn stop_meter(&mut self, index: usize) {
        if let Some(meter) = self.meters[index].take() { self.retired_meters[index] = Some(thread::spawn(move || drop(meter))); }
    }
    fn stop_replay(&mut self) {
        if let Some(replay) = self.replay.take() { self.replay_retiring = Some(thread::spawn(move || drop(replay))); }
    }
    fn start_preview(&mut self) {
        if self.preview_task.is_some() || self.preview_worker.is_some() || self.preview.is_some() || self.preview_retiring.is_some() { return; }
        let (tx, rx) = mpsc::sync_channel(1); self.preview_task = Some(rx); let cancel = self.shutdown.clone(); let gate = self.wayland_preview_running.clone();
        self.preview_worker = Some(thread::spawn(move || { let _ = tx.send(Preview::start(&cancel, gate)); }));
    }
    fn start(&mut self) {
        if self.start_task.is_some() || self.start_worker.is_some() { return; }
        let request = RecordingRequest { mode: self.mode, sources: self.sources.clone(), desktop: self.desktop, mic: self.mic,
            desktop_on: self.desktop_on, mic_on: self.mic_on, denoise: self.denoise, desktop_volume: self.desktop_volume, mic_volume: self.mic_volume,
            directory: self.directory.clone(), stream: self.stream, url: self.url.clone(), key: self.key.clone(), cancel: self.shutdown.clone() };
        let (tx, rx) = mpsc::sync_channel(1); self.start_task = Some(rx); self.status = "Подготовка записи…".into();
        self.start_worker = Some(thread::spawn(move || { let _ = tx.send(request.launch()); }));
    }
    fn toggle_pause(&mut self) {
        if let Some(child) = &self.child {
            let action = if self.paused.is_some() { "CONT" } else { "STOP" };
            let capture_result = self.capture_child.as_ref().map(|capture| signal(capture, action)).unwrap_or(Ok(()));
            match capture_result.and_then(|_| signal(child, action)) {
                Ok(()) => if let Some(since) = self.paused.take() { self.paused_total += since.elapsed(); self.status = "Запись продолжена".into(); } else { self.paused = Some(Instant::now()); self.status = "Запись приостановлена".into(); },
                Err(e) => self.status = e,
            }
        }
    }
    fn stop(&mut self) {
        let mut capture = self.capture_child.take();
        let mut child = self.child.take();
        if self.paused.take().is_some() {
            if let Some(c) = &capture { let _ = signal(c, "CONT"); }
            if let Some(c) = &child { let _ = signal(c, "CONT"); }
        }
        if let Some(c) = &capture { let _ = signal(c, "INT"); }
        if let Some(c) = &mut child {
            if let Some(mut input) = c.stdin.take() { let _ = input.write_all(b"q\n"); }
            else { let _ = signal(c, "INT"); }
        }
        self.force_finalize.store(false, Ordering::Release);
        self.forced_finalization.store(false, Ordering::Release);
        let force = self.force_finalize.clone(); let forced = self.forced_finalization.clone();
        self.finalizer = Some(thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while child.is_some() || capture.is_some() {
                for slot in [&mut child, &mut capture] {
                    if let Some(process) = slot {
                        if force.load(Ordering::Acquire) || Instant::now() >= deadline { forced.store(true, Ordering::Release); terminate(process); *slot = None; }
                        else { match process.try_wait() {
                            Ok(Some(_)) => *slot = None,
                            Err(_) => { forced.store(true, Ordering::Release); terminate(process); *slot = None; },
                            Ok(None) => {}
                        } }
                    }
                }
                if child.is_some() || capture.is_some() { thread::sleep(Duration::from_millis(50)); }
            }
        }));
        self.started = None; self.status = "Запись останавливается; файл завершается.".into();
    }
}
impl Drop for App { fn drop(&mut self) {
    self.shutdown.store(true, Ordering::Release);
    for worker in [&mut self.start_worker, &mut self.replay_worker, &mut self.preview_worker, &mut self.devices_worker] {
        if let Some(worker) = worker.take() { let _ = worker.join(); }
    }
    // Drop any completed-but-undelivered capture before leaving the application.
    self.start_task = None; self.replay_task = None; self.preview_task = None; self.devices_task = None;
    if self.child.is_some() { self.stop(); }
    self.stop_preview(); self.stop_replay();
    for index in 0..2 { self.stop_meter(index); }
    for worker in &mut self.retired_meters { if let Some(worker) = worker.take() { let _ = worker.join(); } }
    if let Some(worker) = self.preview_retiring.take() { let _ = worker.join(); }
    if let Some(worker) = self.replay_retiring.take() { let _ = worker.join(); }
    let deadline = Instant::now() + Duration::from_secs(2);
    while self.finalizer.as_ref().map_or(false, |w| !w.is_finished()) && Instant::now() < deadline { thread::sleep(Duration::from_millis(25)); }
    self.force_finalize.store(true, Ordering::Release);
    if let Some(worker) = self.finalizer.take() { let _ = worker.join(); }
    self.update_stop.store(true, Ordering::Release);
    if let Some(worker) = &self.update_thread { worker.thread().unpark(); }
    self.update_cancel.store(true, Ordering::Release);
    if let Some(worker) = self.update_thread.take() { let _ = worker.join(); }
    if let Some(worker) = self.update_job.take() { let _ = worker.join(); }
} }
impl eframe::App for App {
 fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
    if let Some(child) = &mut self.child { if let Ok(Some(status)) = child.try_wait() { self.status = format!("Процесс завершён: {status}. Подробности: nexora-rec.log в папке записей."); self.child = None; self.started = None; if let Some(mut capture) = self.capture_child.take() { terminate(&mut capture); } } }
    ctx.request_repaint_after(if self.preview.as_ref().map_or(false, |p| p.child.is_some()) || (self.meters_enabled && self.meters.iter().any(Option::is_some)) { Duration::from_millis(100) } else { Duration::from_secs(1) });
    for worker in [&mut self.start_worker, &mut self.replay_worker, &mut self.preview_worker, &mut self.devices_worker] {
        if worker.as_ref().map_or(false, |h| h.is_finished()) { if let Some(h) = worker.take() { let _ = h.join(); } }
    }
    if self.preview_retiring.as_ref().map_or(false, |h| h.is_finished()) {
        if let Some(h) = self.preview_retiring.take() { let _ = h.join(); }
        if self.preview_enabled && !self.updating { self.start_preview(); }
    }
    if self.replay_retiring.as_ref().map_or(false, |h| h.is_finished()) { if let Some(h) = self.replay_retiring.take() { let _ = h.join(); } }
    if let Some(task) = &self.devices_task {
        match task.try_recv() {
            Ok(found) => { self.sources = found; self.desktop = self.sources.iter().position(|s| s.contains(".monitor")).unwrap_or(0); self.mic = self.sources.iter().position(|s| !s.contains(".monitor")).unwrap_or(0); self.devices_task = None; }
            Err(mpsc::TryRecvError::Disconnected) => self.devices_task = None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    if let Some(task) = &self.preview_task {
        match task.try_recv() {
            Ok(Ok(preview)) => { if self.preview_enabled && !self.updating { self.preview = Some(preview); self.preview_error.clear(); } else { self.preview_retiring = Some(thread::spawn(move || drop(preview))); } self.preview_task = None; }
            Ok(Err(error)) => { self.preview_error = error; self.preview_task = None; }
            Err(mpsc::TryRecvError::Disconnected) => self.preview_task = None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    if let Some(task) = &self.replay_task {
        match task.try_recv() {
            Ok(Ok(replay)) => { self.replay = Some(replay); self.status = "Буфер повтора запущен; первые сегменты появятся через несколько секунд.".into(); self.replay_task = None; }
            Ok(Err(error)) => { self.status = error; self.replay_task = None; }
            Err(mpsc::TryRecvError::Disconnected) => { self.status = "Не удалось запустить буфер".into(); self.replay_task = None; }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    if let Some(task) = &self.start_task {
        match task.try_recv() {
            Ok(Ok(mut started)) => { self.child = started.child.take(); self.capture_child = started.capture.take(); self.output = started.output.take(); self.started = Some(Instant::now()); self.paused = None; self.paused_total = Duration::ZERO; self.output_size = 0; self.status = "Запись запущена".into(); self.start_task = None; }
            Ok(Err(error)) => { self.status = error; self.start_task = None; }
            Err(mpsc::TryRecvError::Disconnected) => { self.status = "Не удалось подготовить запись".into(); self.start_task = None; }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    if self.finalizer.as_ref().map_or(false, |worker| worker.is_finished()) {
        if let Some(worker) = self.finalizer.take() { let _ = worker.join(); }
        self.status = if self.forced_finalization.load(Ordering::Acquire) { "Процесс завершён принудительно. Проверьте файл записи.".into() } else { "Запись остановлена.".into() };
        self.gallery_refresh = Instant::now() - Duration::from_secs(10);
    }
    if let Some(task) = &self.gallery_task {
        match task.try_recv() {
            Ok((files, truncated)) => { self.gallery = files; self.gallery_truncated = truncated; self.gallery_task = None; }
            Err(mpsc::TryRecvError::Disconnected) => self.gallery_task = None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    if self.gallery_task.is_none() && self.gallery_refresh.elapsed() >= Duration::from_secs(10) {
        self.gallery_refresh = Instant::now();
        let (tx, rx) = mpsc::sync_channel(1); let dir = self.directory.clone(); let before = self.gallery_before.clone();
        self.gallery_task = Some(rx);
        thread::spawn(move || { let _ = tx.send(scan_gallery(&dir, before.as_deref())); });
    }
    if self.studio_poll.elapsed() >= Duration::from_secs(1) {
        self.studio_poll = Instant::now();
        self.studio_children.retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_)) | Err(_)));
    }
    if let Some(task) = &self.size_task {
        match task.try_recv() {
            Ok(size) => { self.output_size = size; self.size_task = None; }
            Err(mpsc::TryRecvError::Disconnected) => self.size_task = None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    if self.started.is_some() && self.size_task.is_none() && self.size_refresh.elapsed() >= Duration::from_secs(1) {
        self.size_refresh = Instant::now();
        if let Some(path) = self.output.clone() { let (tx, rx) = mpsc::sync_channel(1); self.size_task = Some(rx); thread::spawn(move || { let _ = tx.send(fs::metadata(path).map_or(0, |m| m.len())); }); }
    }
    for (index, selected, enabled) in [(0, self.desktop, self.desktop_on), (1, self.mic, self.mic_on)] {
        if self.retired_meters[index].as_ref().map_or(false, |worker| worker.is_finished()) {
            if let Some(worker) = self.retired_meters[index].take() { let _ = worker.join(); }
        }
        let name = if enabled && self.meters_enabled { self.sources.get(selected).cloned().unwrap_or_default() } else { String::new() };
        let exited = self.meters[index].as_mut().map_or(false, |meter| matches!(meter.child.try_wait(), Ok(Some(_))));
        if exited { self.stop_meter(index); }
        if !self.updating && self.meter_names[index] != name {
            self.stop_meter(index);
            if self.retired_meters[index].is_none() {
                self.meter_names[index] = name.clone();
                if !name.is_empty() { self.meters[index] = Meter::start(&name).ok(); }
            }
        }
    }
    if let Some(message) = self.replay_result.lock().ok().and_then(|mut r| r.take()) { self.status = message; self.gallery_refresh = Instant::now() - Duration::from_secs(10); }
    let update_message = self.update_result.lock().ok().and_then(|mut r| r.take());
    if let Some(message) = update_message {
        self.status = message; self.updating = false;
        if let Some(job) = self.update_job.take() { let _ = job.join(); }
        self.update_stop.store(false, Ordering::Release);
        self.update_thread = Some(start_update_check(self.source_dir.clone(), self.update_available.clone(), self.update_stop.clone()));
        if self.preview_enabled { self.start_preview(); }
    }
    let replay_exited = self.replay.as_mut().and_then(|r| r.child.try_wait().ok().flatten());
    if let Some(code) = replay_exited { self.status = format!("Буфер повтора остановлен: {code}. См. nexora-replay.log и nexora-wayland.log в папке записей"); self.stop_replay(); }
    if let Some(preview) = &mut self.preview {
        let frame = preview.frame.lock().ok().and_then(|mut frame| frame.take());
        if let Some(frame) = frame {
            let image = egui::ColorImage::from_rgba_unmultiplied([640, 360], &frame);
            if let Some(texture) = &mut self.preview_texture { texture.set(image, egui::TextureOptions::LINEAR); }
            else { self.preview_texture = Some(ctx.load_texture("preview", image, egui::TextureOptions::LINEAR)); }
            if preview.child.is_some() { if let Ok(mut recycled) = preview.recycle.lock() { *recycled = Some(frame); } }
        }
        if let Some(message) = preview.error.lock().ok().and_then(|mut e| e.take()) { self.preview_error = message; }
    }
    let preview_exited = self.preview.as_mut().and_then(|p| p.child.as_mut()).and_then(|c| c.try_wait().ok().flatten());
    if let Some(code) = preview_exited { self.preview_error = format!("Предпросмотр завершён: {code}"); self.stop_preview(); self.preview_enabled = false; }
    egui::TopBottomPanel::top("top").show(ctx, |ui| { ui.horizontal(|ui| { ui.heading("NexoraRec"); ui.separator(); ui.label("Запись экрана и звука");
        if self.update_available.load(Ordering::Relaxed) && !self.updating {
            if ui.button("Обновить NexoraRec").clicked() {
                if self.child.is_some() || self.start_task.is_some() || self.finalizer.is_some() || self.replay.is_some() || self.replay_task.is_some() || self.replay_worker.is_some() || self.replay_retiring.is_some() || self.replay_saving.load(Ordering::Acquire) { self.status = "Перед обновлением остановите запись и буфер повтора.".into(); }
                else { self.stop_preview(); for index in 0..2 { self.stop_meter(index); } self.meter_names = [String::new(), String::new()]; self.updating = true; self.update_stop.store(true, Ordering::Release);
                    if let Some(worker) = &self.update_thread { worker.thread().unpark(); }
                    self.update_cancel.store(false, Ordering::Release);
                    self.update_job = Some(run_update(self.source_dir.clone(), self.update_result.clone(), self.update_cancel.clone(), self.update_thread.take())); }
            }
        }
        if self.updating { ui.label("Установка обновления…"); }
    }); });
    egui::SidePanel::left("settings").resizable(false).default_width(260.).show(ctx, |ui| {
        ui.add_enabled_ui(self.child.is_none() && self.start_task.is_none() && self.finalizer.is_none() && !self.updating, |ui| {
            ui.heading("Источник изображения");
            if ui.checkbox(&mut self.preview_enabled, "Показывать предпросмотр").changed() {
                if self.preview_enabled { self.start_preview(); }
                else { self.stop_preview(); }
            }
            ui.selectable_value(&mut self.mode, Mode::Screen, "Весь экран");
            ui.selectable_value(&mut self.mode, Mode::Region, "Окно / область (X11)");
            ui.selectable_value(&mut self.mode, Mode::Camera, "Экран и веб-камера (X11)");
            ui.selectable_value(&mut self.mode, Mode::Audio, "Только звук");
            ui.separator(); ui.heading("Микшер");
            ui.checkbox(&mut self.meters_enabled, "Показывать индикаторы звука");
            if ui.add_enabled(self.devices_task.is_none() && self.devices_worker.is_none(), egui::Button::new("Обновить устройства")).clicked() { let (tx, rx) = mpsc::sync_channel(1); self.devices_task = Some(rx); let cancel = self.shutdown.clone(); self.devices_worker = Some(thread::spawn(move || { let _ = tx.send(sources_with_cancel(&cancel)); })); }
            ui.checkbox(&mut self.desktop_on, "Системный звук");
            egui::ComboBox::from_id_source("desktop").selected_text(self.sources.get(self.desktop).map(String::as_str).unwrap_or("Нет устройств")).show_ui(ui, |ui| { for (i, source) in self.sources.iter().enumerate() { ui.selectable_value(&mut self.desktop, i, source); } });
            ui.add(egui::Slider::new(&mut self.desktop_volume, 0.0..=2.0).text("Громкость"));
            meter_ui(ui, self.meters[0].as_ref(), self.desktop_volume);
            ui.checkbox(&mut self.mic_on, "Микрофон");
            egui::ComboBox::from_id_source("mic").selected_text(self.sources.get(self.mic).map(String::as_str).unwrap_or("Нет устройств")).show_ui(ui, |ui| { for (i, source) in self.sources.iter().enumerate() { ui.selectable_value(&mut self.mic, i, source); } });
            ui.add(egui::Slider::new(&mut self.mic_volume, 0.0..=2.0).text("Громкость"));
            meter_ui(ui, self.meters[1].as_ref(), self.mic_volume);
            ui.checkbox(&mut self.denoise, "Шумоподавление микрофона");
            ui.separator(); ui.checkbox(&mut self.stream, "Трансляция RTMP (X11)");
            if self.stream { ui.label("Адрес RTMP"); ui.text_edit_singleline(&mut self.url); ui.label("Ключ трансляции"); ui.add(egui::TextEdit::singleline(&mut self.key).password(true)); }
        });
    });
    egui::CentralPanel::default().show(ctx, |ui| {
        ui.heading("Студия записи");
        if let Some(texture) = &self.preview_texture { let width = ui.available_width().min(640.); ui.add(egui::Image::new(texture).fit_to_exact_size(egui::vec2(width, width * 360. / 640.))); ui.small(if env::var_os("WAYLAND_DISPLAY").is_some() { "Предпросмотр Wayland: снимки экрана" } else { "Предпросмотр всего экрана X11" }); }
        else { ui.label(if !self.preview_enabled { "Предпросмотр выключен" } else if self.preview_error.is_empty() { "Ожидание изображения…" } else { &self.preview_error }); if self.preview_enabled && self.preview.is_none() && self.preview_task.is_none() && ui.button("Повторить предпросмотр").clicked() { self.start_preview(); } }
        ui.add_space(12.);
        if let Some(started) = self.started { let elapsed = self.paused.map(|p| p.duration_since(started)).unwrap_or_else(|| started.elapsed()).saturating_sub(self.paused_total); let s = elapsed.as_secs(); ui.heading(format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)); if self.output.is_some() { ui.label(format!("Размер: {:.1} МиБ", self.output_size as f64 / 1_048_576.)); } }
        if self.start_task.is_some() { ui.label("Подготовка записи…"); }
        else if self.finalizer.is_some() { ui.label("Завершение записи…"); }
        else if self.child.is_none() { if ui.add_enabled(!self.updating && self.devices_task.is_none(), egui::Button::new(if self.stream { "Начать трансляцию" } else { "Начать запись" })).clicked() { self.start(); } }
        else { ui.horizontal(|ui| { if ui.button(if self.paused.is_some() { "Продолжить" } else { "Пауза" }).clicked() { self.toggle_pause(); } if ui.button("Остановить").clicked() { self.stop(); } }); }
        ui.separator(); ui.heading("Мгновенный повтор");
        ui.horizontal(|ui| { ui.selectable_value(&mut self.replay_seconds, 30, "30 секунд"); ui.selectable_value(&mut self.replay_seconds, 60, "60 секунд"); });
        if self.replay_task.is_some() || self.replay_worker.is_some() || self.replay_retiring.is_some() { ui.label("Подготовка или остановка буфера повтора…"); }
        else if self.replay.is_none() {
            if ui.add_enabled(!self.updating && self.devices_task.is_none(), egui::Button::new("Включить буфер повтора")).clicked() {
                let desktop = if self.desktop_on { self.sources.get(self.desktop).map(|s| (s.clone(), self.desktop_volume, false)) } else { None };
                let mic = if self.mic_on { self.sources.get(self.mic).map(|s| (s.clone(), self.mic_volume, self.denoise)) } else { None };
                let (tx, rx) = mpsc::sync_channel(1); self.replay_task = Some(rx); let cancel = self.shutdown.clone();
                self.replay_worker = Some(thread::spawn(move || { let _ = tx.send(Replay::start(desktop.as_ref().map(|(s, v, d)| (s.as_str(), *v, *d)), mic.as_ref().map(|(s, v, d)| (s.as_str(), *v, *d)), &cancel)); }));
            }
        } else {
            ui.horizontal(|ui| {
                if ui.add_enabled(!self.replay_saving.load(Ordering::Acquire), egui::Button::new("Сохранить повтор")).clicked() { if let Some(replay) = &mut self.replay { replay.save(self.replay_seconds, self.directory.clone(), self.replay_result.clone(), self.replay_saving.clone()); self.status = "Сохранение повтора…".into(); } }
                if ui.add_enabled(!self.replay_saving.load(Ordering::Acquire), egui::Button::new("Выключить буфер")).clicked() { self.stop_replay(); }
            });
        }
        ui.label(&self.status); ui.separator(); ui.heading("Записи"); ui.label(self.directory.display().to_string());
        ui.horizontal(|ui| {
            if self.gallery_before.is_some() && ui.add_enabled(self.gallery_task.is_none(), egui::Button::new("К началу списка")).clicked() { self.gallery_before = None; self.gallery_refresh = Instant::now() - Duration::from_secs(10); }
            if self.gallery_truncated && ui.add_enabled(self.gallery_task.is_none(), egui::Button::new("Следующие записи")).clicked() { self.gallery_before = self.gallery.last().cloned(); self.gallery_refresh = Instant::now() - Duration::from_secs(10); }
        });
            let row_height = ui.spacing().interact_size.y;
            egui::ScrollArea::vertical().show_rows(ui, row_height, self.gallery.len(), |ui, rows| {
                for path in &self.gallery[rows] { ui.horizontal(|ui| { ui.label(path.file_name().unwrap_or_default().to_string_lossy()); if ui.button("В монтаж (NexoraStudio)").clicked() { if self.studio_children.len() >= 16 { self.status = "Слишком много запущенных экземпляров NexoraStudio.".into(); } else { let local = home().join("Nexora/Bin/nexora-studio"); let result = if local.exists() { Command::new(local).arg(path).spawn() } else { Command::new("nexora-studio").arg(path).spawn() }; match result { Ok(child) => self.studio_children.push(child), Err(e) => self.status = format!("Не удалось открыть NexoraStudio: {e}") } } } }); }
            });
    });
 }
}
fn main() -> eframe::Result<()> {
    eframe::run_native("NexoraRec", eframe::NativeOptions::default(), Box::new(|cc| {
        let mut fonts = egui::FontDefinitions::default();
        for path in ["/usr/share/fonts/noto/NotoSans-Regular.ttf", "/usr/share/fonts/TTF/DejaVuSans.ttf", "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"] {
            if let Ok(data) = fs::read(path) { fonts.font_data.insert("cyrillic".into(), egui::FontData::from_owned(data)); fonts.families.get_mut(&egui::FontFamily::Proportional).unwrap().insert(0, "cyrillic".into()); break; }
        }
        egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular); cc.egui_ctx.set_fonts(fonts); Box::<App>::default()
    }))
}

// All capture workers retain ownership of their child and reap it on drop.
fn signal(child: &Child, name: &str) -> Result<(), String> {
    let sig = match name { "STOP" => libc::SIGSTOP, "CONT" => libc::SIGCONT, "INT" => libc::SIGINT, _ => return Err("Неизвестный сигнал".into()) };
    if unsafe { libc::kill(child.id() as libc::pid_t, sig) } == 0 { Ok(()) }
    else { Err(format!("Не удалось отправить сигнал процессу: {}", std::io::Error::last_os_error())) }
}
fn terminate(child: &mut Child) { let _ = child.kill(); let _ = child.wait(); }
fn x11_input(cmd: &mut Command, fps: &str, cancel: &AtomicBool) -> Result<(), String> {
    if env::var_os("WAYLAND_DISPLAY").is_some() { return Err("Захват X11 недоступен в сеансе Wayland. Требуется поддержка портала PipeWire.".into()); }
    let display = env::var("DISPLAY").map_err(|_| "Не найден DISPLAY".to_owned())?;
    let output = command_output(Command::new("xrandr").arg("--current"), cancel, Duration::from_secs(10)).map_err(|_| "Установите xrandr".to_owned())?;
    let text = String::from_utf8_lossy(&output.stdout);
    let words: Vec<_> = text.split_whitespace().collect();
    let pos = words.iter().position(|w| *w == "current").ok_or("Не удалось определить размер экрана")?;
    let width = words.get(pos + 1).and_then(|x| x.parse::<u32>().ok()).ok_or("Не удалось определить ширину экрана")?;
    let height = words.get(pos + 3).and_then(|x| x.trim_end_matches(',').parse::<u32>().ok()).ok_or("Не удалось определить высоту экрана")?;
    cmd.args(["-f", "x11grab", "-framerate", fps, "-video_size", &format!("{width}x{height}"), "-i", &display]);
    Ok(())
}
struct Preview { child: Option<Child>, worker: Option<thread::JoinHandle<()>>, frame: Arc<Mutex<Option<Vec<u8>>>>, recycle: Arc<Mutex<Option<Vec<u8>>>>, stop: Arc<AtomicBool>, error: Arc<Mutex<Option<String>>> }
impl Preview {
    fn start(cancel: &AtomicBool, gate: Arc<AtomicBool>) -> Result<Self, String> {
        let frame = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let recycle = Arc::new(Mutex::new(None));
        if env::var_os("WAYLAND_DISPLAY").is_some() {
            let tools: Vec<&str> = ["spectacle", "grim"].into_iter().filter(|tool| exists(tool)).collect();
            if tools.is_empty() { return Err("Для предпросмотра Wayland установите spectacle или grim.".into()); }
            if gate.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() { return Err("Предыдущий предпросмотр ещё останавливается. Повторите попытку.".into()); }
            let dest = frame.clone(); let stopped = stop.clone(); let errors = error.clone();
            let worker = thread::spawn(move || {
                use std::os::unix::fs::DirBuilderExt;
                let directory = env::temp_dir().join(format!("nexora-preview-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()));
                if fs::DirBuilder::new().mode(0o700).create(&directory).is_err() { if let Ok(mut e) = errors.lock() { *e = Some("Не удалось создать временную папку предпросмотра".into()); } gate.store(false, Ordering::Release); return; }
                let path = directory.join("preview.png");
                let mut failures = 0u32;
                while !stopped.load(Ordering::Relaxed) {
                    let mut success = false;
                    for tool in &tools {
                        if stopped.load(Ordering::Relaxed) { break; }
                        let _ = fs::remove_file(&path);
                        let mut command = Command::new(tool);
                        if *tool == "spectacle" { command.args(["-b", "-n", "-f", "-o"]).arg(&path); }
                        else { command.arg(&path); }
                        use std::os::unix::process::CommandExt;
                        command.process_group(0);
                        let child = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
                        if let Ok(mut child) = child {
                            let deadline = Instant::now() + Duration::from_secs(10);
                            loop {
                                if stopped.load(Ordering::Relaxed) || Instant::now() >= deadline { unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL); } terminate(&mut child); break; }
                                match child.try_wait() {
                                    Ok(Some(status)) => { success = status.success(); break; }
                                    Ok(None) => thread::sleep(Duration::from_millis(50)),
                                    Err(_) => { terminate(&mut child); break; }
                                }
                            }
                        }
                        if success {
                            if let Ok(image) = image::open(&path) {
                                let pixels = image.resize_exact(640, 360, image::imageops::FilterType::Triangle).to_rgba8().into_raw();
                                if let Ok(mut slot) = dest.lock() { *slot = Some(pixels); }
                                break;
                            }
                            success = false;
                        }
                    }
                    let _ = fs::remove_file(&path);
                    if !success { failures = failures.saturating_add(1); if let Ok(mut e) = errors.lock() { *e = Some("Не удалось получить снимок Wayland. Проверьте разрешение захвата экрана.".into()); } } else { failures = 0; }
                    let seconds = if failures == 0 { 1 } else { (1u64 << failures.min(5)).min(30) };
                    thread::park_timeout(Duration::from_secs(seconds));
                }
                let _ = fs::remove_file(path);
                let _ = fs::remove_dir(directory);
                gate.store(false, Ordering::Release);
            });
            return Ok(Self { child: None, worker: Some(worker), frame, recycle, stop, error });
        }
        let mut cmd = Command::new("ffmpeg"); cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
        x11_input(&mut cmd, "10", cancel)?;
        cmd.args(["-an", "-vf", "scale=640:360", "-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"]);
        let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| format!("Не удалось запустить предпросмотр: {e}"))?;
        let mut stdout = match child.stdout.take() { Some(stdout) => stdout, None => { terminate(&mut child); return Err("Нет потока предпросмотра".into()); } };
        let dest = frame.clone(); let recycled = recycle.clone();
        let worker = thread::spawn(move || {
            let mut buffer = vec![0; 640 * 360 * 4];
            loop {
                if stdout.read_exact(&mut buffer).is_err() { break; }
                if let Ok(mut slot) = dest.lock() {
                    let previous = slot.replace(buffer);
                    buffer = previous.or_else(|| recycled.lock().ok().and_then(|mut r| r.take())).unwrap_or_else(|| vec![0; 640 * 360 * 4]);
                } else { break; }
            }
        });
        Ok(Self { child: Some(child), worker: Some(worker), frame, recycle, stop, error })
    }
}
impl Drop for Preview { fn drop(&mut self) { self.stop.store(true, Ordering::Relaxed); if let Some(child) = &mut self.child { terminate(child); } if let Some(worker) = self.worker.take() { worker.thread().unpark(); let _ = worker.join(); } } }
struct Meter { child: Child, worker: Option<thread::JoinHandle<()>>, peak: Arc<AtomicU32> }
impl Meter {
    fn start(source: &str) -> Result<Self, String> {
        let mut child = Command::new("ffmpeg").args(["-hide_banner", "-loglevel", "error", "-nostdin", "-f", "pulse", "-i", source, "-ac", "1", "-ar", "8000", "-f", "s16le", "pipe:1"]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
        let mut stdout = match child.stdout.take() { Some(stdout) => stdout, None => { terminate(&mut child); return Err("Нет потока индикатора".into()); } };
        let peak = Arc::new(AtomicU32::new(0)); let value = peak.clone();
        let worker = thread::spawn(move || {
            let mut bytes = [0u8; 1600];
            while stdout.read_exact(&mut bytes).is_ok() {
                let max = bytes.chunks_exact(2).map(|s| (i16::from_le_bytes([s[0], s[1]]) as i32).unsigned_abs()).max().unwrap_or(0);
                value.store(max, Ordering::Relaxed);
            }
            value.store(0, Ordering::Relaxed);
        });
        Ok(Self { child, worker: Some(worker), peak })
    }
}
impl Drop for Meter { fn drop(&mut self) { terminate(&mut self.child); if let Some(worker) = self.worker.take() { let _ = worker.join(); } } }
fn meter_ui(ui: &mut egui::Ui, meter: Option<&Meter>, volume: f32) {
    let Some(meter) = meter else { ui.small("Индикатор недоступен"); return; };
    let amplitude = meter.peak.load(Ordering::Relaxed) as f32 / 32768. * volume;
    let db = if amplitude > 0.00001 { 20. * amplitude.log10() } else { -100. };
    let fraction = ((db + 60.) / 60.).clamp(0., 1.);
    let color = if db > -3. { egui::Color32::RED } else if db > -12. { egui::Color32::YELLOW } else { egui::Color32::GREEN };
    ui.add(egui::ProgressBar::new(fraction).fill(color).text(format!("{db:.0} дБ")));
}
struct Replay { child: Child, capture: Option<Child>, dir: PathBuf, lock: Arc<Mutex<()>>, export: Option<thread::JoinHandle<()>>, cancel: Arc<AtomicBool> }
impl Replay {
    fn start(desktop: Option<(&str, f32, bool)>, mic: Option<(&str, f32, bool)>, cancel: &AtomicBool) -> Result<Self, String> {
        let dir = env::temp_dir().join(format!("nexora_replay_{}_{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()));
        let mut cmd = Command::new("ffmpeg"); cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
        let mut capture = if env::var_os("WAYLAND_DISPLAY").is_some() {
            let mut capture = start_wayland_capture(30, &home().join("Nexora/Media/Recordings"), cancel)?;
            let pipe = match capture.stdout.take() { Some(pipe) => pipe, None => { terminate(&mut capture); return Err("Нет потока захвата Wayland".into()); } };
            cmd.stdin(Stdio::from(pipe)).args(["-f", "matroska", "-i", "pipe:0"]);
            Some(capture)
        } else { x11_input(&mut cmd, "30", cancel)?; cmd.stdin(Stdio::null()); None };
        if let Err(e) = fs::create_dir_all(&dir) { if let Some(child) = &mut capture { terminate(child); } return Err(e.to_string()); }
        add_mixed_audio(&mut cmd, desktop, mic);
        // Force independently decodable segments and keep more than 60 seconds.
        cmd.args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-force_key_frames", "expr:gte(t,n_forced*5)", "-f", "segment", "-segment_time", "5", "-segment_wrap", "14", "-reset_timestamps", "1"])
            .arg(dir.join("segment_%02d.ts"));
        let logdir = home().join("Nexora/Media/Recordings");
        let log = fs::File::create(logdir.join("nexora-replay.log")).ok();
        cmd.stdout(Stdio::null()).stderr(log.map(Stdio::from).unwrap_or_else(Stdio::null));
        let child = match cmd.spawn() { Ok(child) => child, Err(e) => { if let Some(child) = &mut capture { terminate(child); } let _ = fs::remove_dir_all(&dir); return Err(format!("Не удалось запустить буфер: {e}")); } };
        Ok(Self { child, capture, dir, lock: Arc::new(Mutex::new(())), export: None, cancel: Arc::new(AtomicBool::new(false)) })
    }
    fn save(&mut self, seconds: usize, target: PathBuf, result: Arc<Mutex<Option<String>>>, busy: Arc<AtomicBool>) {
        if busy.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() { return; }
        if let Some(handle) = self.export.take() { let _ = handle.join(); }
        let dir = self.dir.clone(); let lock = self.lock.clone(); let cancel = self.cancel.clone();
        self.export = Some(thread::spawn(move || {
            let work = env::temp_dir().join(format!("nexora_export_{}_{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()));
            let outcome = (|| -> Result<PathBuf, String> {
                fs::create_dir_all(&work).map_err(|e| e.to_string())?;
                let guard = lock.lock().map_err(|e| e.to_string())?;
                let mut entries: Vec<_> = fs::read_dir(&dir).map_err(|e| e.to_string())?.flatten().filter_map(|e| { let path = e.path(); let meta = e.metadata().ok()?; if path.extension()?.to_str()? != "ts" { return None; } Some((meta.modified().ok()?, path)) }).collect();
                entries.sort_by_key(|x| x.0);
                // The newest segment is still being written and must not be exported.
                entries.pop();
                if entries.is_empty() { return Err("Ещё нет завершённых сегментов повтора.".into()); }
                let start = entries.len().saturating_sub(seconds / 5); let mut list = String::new();
                for (i, (_, path)) in entries[start..].iter().enumerate() {
                    let copy = work.join(format!("{i:02}.ts")); copy_cancellable(path, &copy, &cancel)?;
                    list.push_str(&format!("file '{i:02}.ts'\n"));
                }
                drop(guard);
                let list_path = work.join("list.txt"); fs::write(&list_path, list).map_err(|e| e.to_string())?;
                fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                let name = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
                let output = target.join(format!("Replay_{name}.mp4"));
                let mut command = Command::new("ffmpeg");
                command.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-f", "concat", "-safe", "0", "-i"]).arg(&list_path).args(["-c", "copy", "-movflags", "+faststart"]).arg(&output).stdout(Stdio::null()).stderr(Stdio::null());
                match run_cancellable(&mut command, &cancel, Duration::from_secs(180)) {
                    Ok(status) if status.success() => {},
                    Ok(status) => { let _ = fs::remove_file(&output); return Err(format!("Ошибка объединения сегментов: {status}")); },
                    Err(error) => { let _ = fs::remove_file(&output); return Err(error); }
                }
                Ok(output)
            })();
            let _ = fs::remove_dir_all(work);
            let message = match outcome { Ok(path) => format!("Повтор сохранён: {}", path.display()), Err(e) => format!("Не удалось сохранить повтор: {e}") };
            if let Ok(mut slot) = result.lock() { *slot = Some(message); }
            busy.store(false, Ordering::Release);
        }));
    }
}
impl Drop for Replay { fn drop(&mut self) {
    self.cancel.store(true, Ordering::Release);
    if let Some(handle) = self.export.take() { let _ = handle.join(); }
    if let Some(capture) = &mut self.capture { terminate(capture); }
    terminate(&mut self.child);
    if let Ok(_guard) = self.lock.lock() { let _ = fs::remove_dir_all(&self.dir); }
} }

fn git(dir: &Path, args: &[&str], cancel: &AtomicBool) -> Result<std::process::Output, String> {
    command_output(Command::new("git").current_dir(dir).env("GIT_TERMINAL_PROMPT", "0").args(args), cancel, Duration::from_secs(10)).map_err(|e| format!("Не удалось запустить git: {e}"))
}
// A network check is cancellable, bounded and runs at most once every six hours.
fn start_update_check(dir: PathBuf, available: Arc<AtomicBool>, stop: Arc<AtomicBool>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        loop {
            if stop.load(Ordering::Acquire) { break; }
            if dir.join(".git").exists() {
                let mut fetch = Command::new("git");
                fetch.current_dir(&dir).env("GIT_TERMINAL_PROMPT", "0").args(["fetch", "--quiet"]).stdout(Stdio::null()).stderr(Stdio::null());
                if run_cancellable(&mut fetch, &stop, Duration::from_secs(30)).map_or(false, |s| s.success()) && !stop.load(Ordering::Acquire) {
                    let head = git(&dir, &["rev-parse", "HEAD"], &stop);
                    let upstream = git(&dir, &["rev-parse", "@{u}"], &stop);
                    let ahead = git(&dir, &["merge-base", "--is-ancestor", "HEAD", "@{u}"], &stop);
                    if let (Ok(head), Ok(upstream), Ok(ahead)) = (head, upstream, ahead) {
                        available.store(head.status.success() && upstream.status.success() && ahead.status.success() && head.stdout != upstream.stdout, Ordering::Relaxed);
                    }
                }
            }
            if stop.load(Ordering::Acquire) { return; }
            thread::park_timeout(Duration::from_secs(6 * 60 * 60));
        }
    })
}
fn run_cancellable(cmd: &mut Command, stop: &AtomicBool, timeout: Duration) -> Result<std::process::ExitStatus, String> {
    use std::os::unix::process::CommandExt;
    if stop.load(Ordering::Acquire) { return Err("Операция отменена".into()); }
    cmd.process_group(0);
    let mut child = cmd.stdin(Stdio::null()).spawn().map_err(|e| e.to_string())?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Err(e) => { terminate(&mut child); return Err(e.to_string()); },
            Ok(None) => {}
        }
        if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL); }
            terminate(&mut child); return Err("Операция отменена или истекло время ожидания".into());
        }
        thread::sleep(Duration::from_millis(100));
    }
}
fn run_update(dir: PathBuf, result: Arc<Mutex<Option<String>>>, stop: Arc<AtomicBool>, checker: Option<thread::JoinHandle<()>>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        if let Some(checker) = checker { let _ = checker.join(); }
        let update = (|| -> Result<(), String> {
            let logdir = home().join("Nexora/Media/Recordings"); fs::create_dir_all(&logdir).map_err(|e| e.to_string())?;
            let logpath = logdir.join("nexora-update.log");
            let status_path = logdir.join(".nexora-update-status");
            let status_file = fs::File::create(&status_path).map_err(|e| e.to_string())?;
            let mut status = Command::new("git");
            status.current_dir(&dir).env("GIT_TERMINAL_PROMPT", "0").args(["status", "--porcelain"]).stdout(Stdio::from(status_file)).stderr(Stdio::null());
            let status_result = run_cancellable(&mut status, &stop, Duration::from_secs(30));
            let dirty = fs::metadata(&status_path).map_or(true, |m| m.len() != 0);
            let _ = fs::remove_file(&status_path);
            if !status_result?.success() || dirty { return Err("Обновление отменено: в репозитории есть незакоммиченные изменения.".into()); }
            let log = fs::File::create(&logpath).map_err(|e| e.to_string())?;
            let mut pull = Command::new("git");
            pull.current_dir(&dir).env("GIT_TERMINAL_PROMPT", "0").args(["pull", "--ff-only"]).stdout(Stdio::from(log.try_clone().map_err(|e| e.to_string())?)).stderr(Stdio::from(log.try_clone().map_err(|e| e.to_string())?));
            if !run_cancellable(&mut pull, &stop, Duration::from_secs(120))?.success() { return Err(format!("Не удалось обновить исходники. Журнал: {}", logpath.display())); }
            let mut build = Command::new("cargo");
            build.current_dir(&dir).args(["build", "--release"]).stdout(Stdio::from(log.try_clone().map_err(|e| e.to_string())?)).stderr(Stdio::from(log));
            if !run_cancellable(&mut build, &stop, Duration::from_secs(1800))?.success() { return Err(format!("Ошибка сборки. Журнал: {}", logpath.display())); }
            if stop.load(Ordering::Acquire) { return Err("Обновление отменено".into()); }
            let destination = home().join("Nexora/Bin/nexora-rec");
            let parent = destination.parent().ok_or("Некорректный путь установки")?;
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            let temporary = parent.join(format!(".nexora-rec-{}", std::process::id()));
            fs::copy(dir.join("target/release/nexora-rec"), &temporary).map_err(|e| e.to_string())?;
            if let Err(e) = fs::rename(&temporary, &destination) { let _ = fs::remove_file(&temporary); return Err(e.to_string()); }
            if stop.load(Ordering::Acquire) { return Err("Обновление отменено".into()); }
            use std::os::unix::process::CommandExt;
            Err(format!("Не удалось перезапустить приложение: {}", Command::new(destination).current_dir(&dir).exec()))
        })();
        if let Err(error) = update { if let Ok(mut slot) = result.lock() { *slot = Some(error); } }
    })
}

// Both screen and microphone inputs use PulseAudio's PipeWire compatibility layer.
fn add_mixed_audio(cmd: &mut Command, desktop: Option<(&str, f32, bool)>, mic: Option<(&str, f32, bool)>) {
    let mut filters = Vec::new();
    for (index, (source, volume, denoise)) in [desktop, mic].into_iter().flatten().enumerate() {
        cmd.args(["-thread_queue_size", "1024", "-f", "pulse", "-i", source]);
        filters.push(format!("[{}:a]{}volume={}[a{}]", index + 1, if denoise { "afftdn," } else { "" }, volume, index));
    }
    let count = filters.len();
    if count == 2 { filters.push("[a0][a1]amix=inputs=2:duration=longest:normalize=0[aout]".into()); }
    if count > 0 {
        cmd.args(["-filter_complex", &filters.join(";"), "-map", "0:v:0", "-map", if count == 2 { "[aout]" } else { "[a0]" }, "-c:a", "aac", "-b:a", "192k"]);
    } else { cmd.args(["-map", "0:v:0", "-an"]); }
}
fn start_wayland_capture(fps: u32, logdir: &Path, cancel: &AtomicBool) -> Result<Child, String> {
    if !exists("wf-recorder") { return Err("Для этого способа записи Wayland требуется wf-recorder.".into()); }
    fs::create_dir_all(logdir).map_err(|e| e.to_string())?;
    let outputs = command_output(Command::new("wf-recorder").arg("-L"), cancel, Duration::from_secs(10)).map_err(|e| e.to_string())?;
    if !outputs.status.success() {
        return Err("Композитор не поддерживает захват wf-recorder (wlr-screencopy). В KDE Plasma необходим захват через портал PipeWire, который пока не реализован.".into());
    }
    let text = String::from_utf8_lossy(&outputs.stdout);
    let output = text.lines().find_map(|line| line.split_once("Name: ").map(|(_, name)| name.split_whitespace().next().unwrap_or(""))).filter(|s| !s.is_empty());
    let mut cmd = Command::new("wf-recorder");
    cmd.args(["-y", "-m", "matroska", "-c", "libx264", "-f", "pipe:1", "-r", &fps.to_string()]);
    if let Some(output) = output { cmd.args(["-o", output]); }
    let log = fs::File::create(logdir.join("nexora-wayland.log")).map_err(|e| e.to_string())?;
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::from(log)).spawn().map_err(|e| format!("Не удалось запустить wf-recorder: {e}"))
}
fn start_wayland_recording(output: &Path, desktop: Option<(&str, f32, bool)>, mic: Option<(&str, f32, bool)>, logdir: &Path, cancel: &AtomicBool) -> Result<(Child, Child), String> {
    let mut capture = start_wayland_capture(60, logdir, cancel)?;
    let pipe = match capture.stdout.take() { Some(pipe) => pipe, None => { terminate(&mut capture); return Err("Нет потока захвата Wayland".into()); } };
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "matroska", "-i", "pipe:0"])
        .stdin(Stdio::from(pipe)).stdout(Stdio::null());
    add_mixed_audio(&mut cmd, desktop, mic);
    // wf-recorder already encodes H.264; remux it instead of encoding a second time.
    cmd.args(["-c:v", "copy"]).arg(output);
    let log = match fs::File::create(logdir.join("nexora-rec.log")) { Ok(log) => log, Err(e) => { terminate(&mut capture); return Err(e.to_string()); } };
    cmd.stderr(Stdio::from(log));
    match cmd.spawn() { Ok(child) => Ok((capture, child)), Err(e) => { terminate(&mut capture); Err(format!("Не удалось запустить ffmpeg: {e}")) } }
}

// Keep the gallery bounded even when the recording directory is very large.
fn scan_gallery(dir: &Path, before: Option<&Path>) -> (Vec<PathBuf>, bool) {
    use std::{cmp::Reverse, collections::BinaryHeap};
    const LIMIT: usize = 2000;
    let mut files = BinaryHeap::<Reverse<PathBuf>>::new();
    let mut truncated = false;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if before.map_or(false, |cursor| path.as_path() >= cursor) { continue; }
            if !matches!(path.extension().and_then(|s| s.to_str()), Some("mkv" | "mp4" | "mka")) { continue; }
            files.push(Reverse(path));
            if files.len() > LIMIT { files.pop(); truncated = true; }
        }
    }
    let mut files: Vec<_> = files.into_iter().map(|Reverse(path)| path).collect();
    files.sort_unstable_by(|a, b| b.cmp(a));
    (files, truncated)
}

// Bound the lifetime of external probes, including a user-cancelled region selection.
fn command_output(cmd: &mut Command, cancel: &AtomicBool, timeout: Duration) -> std::io::Result<std::process::Output> {
    use std::{os::fd::AsRawFd, os::unix::process::CommandExt};
    if cancel.load(Ordering::Acquire) { return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "отменено")); }
    cmd.process_group(0).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd.spawn()?;
    let mut stdout = child.stdout.take().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "нет потока вывода"))?;
    let fd = stdout.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        let error = std::io::Error::last_os_error(); terminate(&mut child); return Err(error);
    }
    let done = Arc::new(AtomicBool::new(false)); let reader_done = done.clone();
    let reader = thread::spawn(move || {
        const LIMIT: usize = 256 * 1024;
        let mut result = Vec::new(); let mut chunk = [0u8; 8192];
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => { let keep = n.min(LIMIT.saturating_sub(result.len())); result.extend_from_slice(&chunk[..keep]); },
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if reader_done.load(Ordering::Acquire) { break; }
                    thread::sleep(Duration::from_millis(25));
                },
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        result
    });
    let deadline = Instant::now() + timeout;
    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Err(e) => { unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL); } terminate(&mut child); break Err(e); },
            Ok(None) => {}
        }
        if cancel.load(Ordering::Acquire) || Instant::now() >= deadline {
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL); }
            terminate(&mut child);
            break Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "время ожидания истекло"));
        }
        thread::sleep(Duration::from_millis(50));
    };
    done.store(true, Ordering::Release);
    let stdout = reader.join().map_err(|_| std::io::Error::new(std::io::ErrorKind::Other, "ошибка чтения вывода"))?;
    Ok(std::process::Output { status: result?, stdout, stderr: Vec::new() })
}

fn copy_cancellable(from: &Path, to: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let mut source = fs::File::open(from).map_err(|e| e.to_string())?;
    let mut dest = fs::File::create(to).map_err(|e| e.to_string())?;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        if cancel.load(Ordering::Acquire) { return Err("Сохранение повтора отменено".into()); }
        let n = source.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 { return Ok(()); }
        dest.write_all(&buffer[..n]).map_err(|e| e.to_string())?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            let path = env::temp_dir().join(format!("nexora-test-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
            fs::create_dir(&path).unwrap(); Self(path)
        }
    }
    impl Drop for TestDir { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }
    #[test]
    fn gallery_pages_are_bounded_without_losing_files() {
        let dir = TestDir::new();
        for i in 0..2002 { fs::write(dir.0.join(format!("{i:04}.mkv")), b"").unwrap(); }
        fs::write(dir.0.join("ignored.txt"), b"").unwrap();
        let (first, more) = scan_gallery(&dir.0, None);
        assert_eq!(first.len(), 2000); assert!(more);
        assert_eq!(first[0].file_name().unwrap(), "2001.mkv");
        let (second, more) = scan_gallery(&dir.0, Some(first.last().unwrap()));
        assert_eq!(second.len(), 2); assert!(!more);
        assert_eq!(second[0].file_name().unwrap(), "0001.mkv");
    }
    #[test]
    fn cancelled_copy_stops_and_successful_copy_matches() {
        let dir = TestDir::new(); let src = dir.0.join("source"); let dst = dir.0.join("target");
        fs::write(&src, vec![42; 100_000]).unwrap();
        let stop = AtomicBool::new(true); assert!(copy_cancellable(&src, &dst, &stop).is_err());
        stop.store(false, Ordering::Release); copy_cancellable(&src, &dst, &stop).unwrap();
        assert_eq!(fs::read(src).unwrap(), fs::read(dst).unwrap());
    }
    #[test]
    fn command_output_is_capped_and_does_not_deadlock_on_large_output() {
        let cancel = AtomicBool::new(false);
        let output = command_output(Command::new("sh").args(["-c", "head -c 524288 /dev/zero"]), &cancel, Duration::from_secs(5)).unwrap();
        assert!(output.status.success()); assert_eq!(output.stdout.len(), 256 * 1024);
    }
    #[test]
    fn cancel_reaps_external_command_promptly() {
        let cancel = Arc::new(AtomicBool::new(false)); let worker_stop = cancel.clone();
        let worker = thread::spawn(move || run_cancellable(Command::new("sh").args(["-c", "sleep 30"]), &worker_stop, Duration::from_secs(60)));
        thread::sleep(Duration::from_millis(150)); let now = Instant::now(); cancel.store(true, Ordering::Release);
        assert!(worker.join().unwrap().is_err()); assert!(now.elapsed() < Duration::from_secs(3));
    }
}
