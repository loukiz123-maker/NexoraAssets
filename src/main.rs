use eframe::egui;
mod scene_store;
use std::{env, fs, path::{Path, PathBuf}, process::{Child, Command, Stdio}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}, io::{BufRead, BufReader, Read, Write}, sync::{mpsc, Arc, Mutex, atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering}}, thread};

#[derive(PartialEq, Clone, Copy)]
enum Mode { Screen, Region, Camera, Audio }

#[derive(Clone)]
struct Scene { name: String, mode: Mode, desktop_on: bool, mic_on: bool,
    desktop_source: Option<String>, mic_source: Option<String>, desktop_volume: f32, mic_volume: f32, denoise: bool }

struct App {
    mode: Mode, scenes: Vec<Scene>, scene_index: usize, scene_name: String,
    scene_path: PathBuf, scene_last_saved: String, scene_candidate: String, scene_changed_at: Instant, scene_save_worker: Option<thread::JoinHandle<(String, Result<(), String>)>>, scene_error: Option<String>, restore_scene: bool, confirm_delete_scene: bool,
    sources: Vec<String>, desktop: usize, mic: usize, desktop_valid: bool, mic_valid: bool,
    desktop_on: bool, mic_on: bool, denoise: bool, desktop_volume: f32, mic_volume: f32,
    child: Option<Child>, capture_child: Option<Child>, started: Option<Instant>, output: Option<PathBuf>,
    portal_status: Option<Arc<PortalStatus>>, preview_frames: u64, preview_fps: f32, preview_fps_at: Instant,
    status: String, last_error: String, directory: PathBuf, directory_input: String, stream: bool, url: String, key: String,
    target_fps: u32, output_height: u32, bitrate: u32, mp4: bool, low_memory: bool,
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
    preview_enabled: bool, meters_enabled: bool, wayland_legacy: bool, wayland_preview_running: Arc<AtomicBool>, pending_recording: bool,
    gallery_open: bool, gallery_before: Option<PathBuf>, gallery: Vec<PathBuf>, gallery_truncated: bool, gallery_task: Option<mpsc::Receiver<GalleryResult>>, gallery_refresh: Instant,
    size_refresh: Instant, size_task: Option<mpsc::Receiver<u64>>, output_size: u64,
    studio_children: Vec<Child>, studio_poll: Instant,
    replay_saving: Arc<AtomicBool>, finalizer: Option<thread::JoinHandle<()>>, force_finalize: Arc<AtomicBool>, forced_finalization: Arc<AtomicBool>, finalization_error: Arc<Mutex<Option<String>>>,
}

fn home() -> PathBuf { env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")) }
fn available_audio_sources(cancel: &AtomicBool) -> Result<Vec<String>, String> {
    let output = command_output(Command::new("pactl").args(["list", "sources", "short"]), cancel, Duration::from_secs(10))
        .map_err(|e| format!("Не удалось проверить аудиоустройства через pactl: {e}"))?;
    if !output.status.success() { return Err("Не удалось получить аудиоустройства. Проверьте PipeWire/PulseAudio и pactl.".into()); }
    Ok(String::from_utf8_lossy(&output.stdout).lines().take(512)
        .filter_map(|line| line.split('\t').nth(1).map(str::to_owned)).collect())
}
fn sources_with_cancel(cancel: &AtomicBool) -> Vec<String> { available_audio_sources(cancel).unwrap_or_default() }
// Reserve a new output atomically rather than selecting an existing recording.
fn reserve_output_path(directory: &Path, prefix: &str, extension: &str) -> Result<PathBuf, String> {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    for sequence in 0..1000 {
        let path = directory.join(format!("{}-{}-{}-{}.{}", prefix, stamp, std::process::id(), sequence, extension));
        match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Не удалось создать файл записи: {e}")),
        }
    }
    Err("Не удалось подобрать свободное имя файла записи.".into())
}
fn reserve_recording_path(directory: &Path, extension: &str) -> Result<PathBuf, String> {
    reserve_output_path(directory, "Запись", extension)
}
fn make_temporary_dir(prefix: &str) -> Result<PathBuf, String> {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    for sequence in 0..1000 {
        let path = env::temp_dir().join(format!("{}_{}_{}_{}", prefix, std::process::id(), stamp, sequence));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Не удалось создать временную папку: {e}")),
        }
    }
    Err("Не удалось создать уникальную временную папку.".into())
}
fn expected_capture_exit(status: std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    status.success() || status.signal() == Some(libc::SIGINT) || status.code() == Some(128 + libc::SIGINT)
}
fn select_audio_device(sources: &[String], previous: Option<&str>, monitor: bool) -> (usize, bool) {
    if let Some(previous) = previous {
        return match sources.iter().position(|source| source == previous) {
            Some(index) => (index, false), None => (0, true),
        };
    }
    match sources.iter().position(|source| source.contains(".monitor") == monitor) {
        Some(index) => (index, false), None => (0, true),
    }
}
fn exists(command: &str) -> bool { Command::new("sh").args(["-c", "command -v \"$1\" >/dev/null 2>&1", "sh", command]).status().map(|s| s.success()).unwrap_or(false) }
fn encoder(cancel: &AtomicBool) -> &'static str {
    // A one-frame encode checks the device and driver, not just the compiled encoder list.
    if Path::new("/dev/dri/renderD128").exists() {
        let mut probe = Command::new("ffmpeg");
        probe.args(["-hide_banner", "-loglevel", "error", "-vaapi_device", "/dev/dri/renderD128",
            "-f", "lavfi", "-i", "color=size=64x64:rate=1", "-frames:v", "1",
            "-vf", "format=nv12,hwupload", "-c:v", "h264_vaapi", "-f", "null", "-"]);
        if command_output(&mut probe, cancel, Duration::from_secs(10)).map_or(false, |o| o.status.success()) { return "h264_vaapi"; }
    }
    "libx264"
}
struct RecordingRequest {
    mode: Mode, sources: Vec<String>, desktop: usize, mic: usize, desktop_on: bool, mic_on: bool,
    denoise: bool, desktop_volume: f32, mic_volume: f32, directory: PathBuf, stream: bool, url: String, key: String,
    target_fps: u32, output_height: u32, bitrate: u32, mp4: bool, low_memory: bool,
    preview_enabled: bool, wayland_legacy: bool, cancel: Arc<AtomicBool>,
}
struct GalleryResult { directory: PathBuf, before: Option<PathBuf>, files: Vec<PathBuf>, truncated: bool }
impl GalleryResult {
    fn matches(&self, directory: &Path, before: Option<&Path>) -> bool {
        self.directory == directory && self.before.as_deref() == before
    }
}
struct PortalStatus { ready: AtomicBool, stderr_done: AtomicBool, fps_ready: AtomicBool, fps: AtomicU32, input_fps: AtomicU32, rate_dropped: AtomicU64, stage: Mutex<String>, desktop_ready: AtomicBool, mic_ready: AtomicBool, desktop_peak: AtomicU32, mic_peak: AtomicU32, error: Mutex<Option<String>> }
struct RecordingStart { child: Option<Child>, capture: Option<Child>, output: Option<PathBuf>, preview: Option<Preview>, portal_status: Option<Arc<PortalStatus>> }
impl Drop for RecordingStart { fn drop(&mut self) {
    if let Some(child) = &mut self.child { terminate(child); }
    if let Some(child) = &mut self.capture { terminate(child); }
} }
impl RecordingRequest {
    fn launch(&self) -> Result<RecordingStart, String> {
        let portal = env::var_os("WAYLAND_DISPLAY").is_some() && self.mode != Mode::Audio && !self.wayland_legacy;
        if !portal && !exists("ffmpeg") { return Err("Не найден ffmpeg. Установите ffmpeg и повторите попытку.".into()); }
        if self.desktop_on || self.mic_on {
            let available = available_audio_sources(&self.cancel)?;
            for (enabled, index, label) in [(self.desktop_on, self.desktop, "системного звука"), (self.mic_on, self.mic, "микрофона")] {
                if enabled {
                    let selected = self.sources.get(index).ok_or_else(|| format!("Не выбран источник {label}."))?;
                    if !available.contains(selected) { return Err(format!("Источник {label} недоступен: {selected}. Обновите устройства и выберите другой.")); }
                }
            }
        }
        fs::create_dir_all(&self.directory).map_err(|e| format!("Не удалось создать папку: {e}"))?;
        let output = if self.stream { PathBuf::new() } else {
            reserve_recording_path(&self.directory, if self.mode == Mode::Audio { "mka" } else if self.mp4 { "mp4" } else { "mkv" })?
        };
        let child; let mut capture_child = None; let mut portal_preview = None; let mut portal_status = None;
        let wayland = env::var_os("WAYLAND_DISPLAY").is_some();
        if self.mode != Mode::Audio && wayland {
            if self.wayland_legacy {
                if self.mode != Mode::Screen || self.stream { return Err("Режим wf-recorder поддерживает только запись экрана без трансляции.".into()); }
                let desktop = if self.desktop_on { Some((self.sources.get(self.desktop).ok_or("Источник системного звука не найден")?.as_str(), self.desktop_volume, false)) } else { None };
                let mic = if self.mic_on { Some((self.sources.get(self.mic).ok_or("Источник микрофона не найден")?.as_str(), self.mic_volume, self.denoise)) } else { None };
                if self.output_height != 0 { return Err("Изменение разрешения в режиме wf-recorder пока недоступно. Выберите исходное разрешение или портал.".into()); }
                let (capture, encoder) = start_wayland_recording(&output, desktop, mic, &self.directory, self.target_fps, &self.cancel)?;
                capture_child = Some(capture); child = Some(encoder);
            } else {
                if !matches!(self.mode, Mode::Screen | Mode::Region) || self.stream {
                    return Err("Через портал пока поддерживается запись экрана или окна без трансляции и веб-камеры.".into());
                }
                if self.denoise && self.mic_on { return Err("Шумоподавление пока недоступно в записи через портал. Отключите его перед началом записи.".into()); }
                let desktop = if self.desktop_on { Some((self.sources.get(self.desktop).ok_or("Источник системного звука не найден")?.as_str(), self.desktop_volume)) } else { None };
                let mic = if self.mic_on { Some((self.sources.get(self.mic).ok_or("Источник микрофона не найден")?.as_str(), self.mic_volume)) } else { None };
                let (process, preview, status) = start_portal_recording(&output, desktop, mic, &self.directory, self.preview_enabled, self.target_fps, self.output_height, self.bitrate, self.mp4, self.low_memory)?;
                child = Some(process); portal_preview = Some(preview); portal_status = Some(status);
            }
        } else {
            let mut cmd = Command::new("ffmpeg");
            cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
            let mut inputs = 0;
            if self.mode != Mode::Audio {
                let display = env::var("DISPLAY").map_err(|_| "Не найден DISPLAY для X11".to_owned())?;
                cmd.args(["-f", "x11grab", "-framerate", &self.target_fps.to_string()]);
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
            if self.mode == Mode::Camera {
                let scale = if self.output_height == 0 { String::new() } else { format!(",scale={}:{}", self.output_height * 16 / 9, self.output_height) };
                filters.push(format!("[1:v]scale=320:-2[cam];[0:v][cam]overlay=W-w-24:H-h-24{scale}[v]"));
            }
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
                let scale = if self.output_height == 0 { String::new() } else { format!("scale={}:{},", self.output_height * 16 / 9, self.output_height) };
                if self.mode != Mode::Camera && encoder(&self.cancel) == "h264_vaapi" {
                    cmd.args(["-vaapi_device", "/dev/dri/renderD128", "-vf", &format!("{scale}format=nv12,hwupload"), "-c:v", "h264_vaapi"]);
                } else {
                    if self.mode != Mode::Camera && self.output_height != 0 { cmd.args(["-vf", scale.trim_end_matches(',')]); }
                    cmd.args(["-c:v", "libx264", "-preset", "ultrafast"]);
                }
                cmd.args(["-b:v", &format!("{}k", self.bitrate)]);
            }
            if !audio.is_empty() { cmd.args(["-map", if audio.len() > 1 { "[aout]" } else { "[a0]" }, "-c:a", "aac", "-b:a", "192k"]); }
            if self.stream {
                if self.mode == Mode::Audio { return Err("Стрим только со screen-видео".into()); }
                if !(self.url.starts_with("rtmp://") || self.url.starts_with("rtmps://")) || self.key.is_empty() { return Err("Укажите RTMP-адрес и ключ трансляции".into()); }
                cmd.args(["-f", "flv", &format!("{}/{}", self.url.trim_end_matches('/'), self.key)]);
            } else { cmd.arg(&output); }
            // FFmpeg can echo RTMP URLs including stream keys on errors. Never log them.
            let stderr = if self.stream { Stdio::null() } else { Stdio::from(fs::File::create(self.directory.join("nexora-rec.log")).map_err(|e| e.to_string())?) };
            child = Some(cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(stderr).spawn().map_err(|e| format!("Не удалось запустить ffmpeg: {e}"))?);
        }
        let result = RecordingStart { child, capture: capture_child, output: if self.stream { None } else { Some(output) }, preview: portal_preview, portal_status };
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
        // On Wayland do not open a portal session until the user asks for one.
        // A separate idle preview would otherwise prompt once here and again for recording.
        let wayland_preview_running = Arc::new(AtomicBool::new(false));
        let (preview_task, preview_worker) = if env::var_os("WAYLAND_DISPLAY").is_some() {
            (None, None)
        } else {
            let (tx, rx) = mpsc::sync_channel(1);
            let cancel = shutdown.clone(); let gate = wayland_preview_running.clone();
            (Some(rx), Some(thread::spawn(move || { let _ = tx.send(Preview::start(&cancel, gate)); })))
        };
        let source_dir = env::var_os("NEXORAREC_SOURCE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
        let update_available = Arc::new(AtomicBool::new(false));
        let update_stop = Arc::new(AtomicBool::new(false));
        let update_thread = Some(start_update_check(source_dir.clone(), update_available.clone(), update_stop.clone()));
        let preview = None; let preview_error = String::new();
        let config = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(".config"));
        let scene_path = config.join("nexora-rec/scenes-v1.txt");
        let default_scene = Scene { name: "Сцена 1".into(), mode: Mode::Screen, desktop_on: true, mic_on: false, desktop_source: None, mic_source: None, desktop_volume: 1., mic_volume: 1., denoise: false };
        let (scenes, scene_index, scene_error, restore_scene, scene_last_saved) = match scene_store::load(&scene_path) {
            Ok(Some((scenes, index))) => { let saved = scene_store::encode(&scenes, index); (scenes, index, None, true, saved) },
            Ok(None) => (vec![default_scene], 0, None, false, String::new()),
            Err(e) => (vec![default_scene], 0, Some(format!("Не удалось загрузить сцены: {e}. Файл не будет перезаписан.")), false, String::new()),
        };
        let initial_name = scenes[scene_index].name.clone(); let initial_mode = scenes[scene_index].mode;
        Self { start_task: None, replay_task: None, preview_task, devices_task: Some(devices_rx), start_worker: None, replay_worker: None, preview_worker, devices_worker, shutdown, update_stop, update_cancel: Arc::new(AtomicBool::new(false)), update_thread, update_job: None, preview_enabled: true, meters_enabled: true, wayland_legacy: false, wayland_preview_running, pending_recording: false,
            gallery_open: false, gallery_before: None, gallery: Vec::new(), gallery_truncated: false, gallery_task: None, gallery_refresh: Instant::now() - Duration::from_secs(10),
            size_refresh: Instant::now() - Duration::from_secs(1), size_task: None, output_size: 0,
            studio_children: Vec::new(), studio_poll: Instant::now(),
            replay_saving: Arc::new(AtomicBool::new(false)), finalizer: None, force_finalize: Arc::new(AtomicBool::new(false)), forced_finalization: Arc::new(AtomicBool::new(false)), finalization_error: Arc::new(Mutex::new(None)),
            preview, preview_retiring: None, replay_retiring: None, preview_texture: None, preview_error, paused: None, paused_total: Duration::ZERO,
            meters: [None, None], retired_meters: [None, None], meter_names: [String::new(), String::new()], replay: None, replay_seconds: 30,
            replay_result: Arc::new(Mutex::new(None)), update_available, update_result: Arc::new(Mutex::new(None)), updating: false, source_dir,
            mode: initial_mode, scenes, scene_index, scene_name: initial_name, scene_path, scene_last_saved, scene_candidate: String::new(), scene_changed_at: Instant::now(), scene_save_worker: None, scene_error, restore_scene, confirm_delete_scene: false, sources, desktop, mic, desktop_valid: false, mic_valid: false, capture_child: None, portal_status: None, preview_frames: 0, preview_fps: 0., preview_fps_at: Instant::now(), desktop_on: true, mic_on: false, denoise: false, desktop_volume: 1., mic_volume: 1., child: None, started: None, output: None, status: "Готово к работе".into(), last_error: String::new(), directory: home().join("Nexora/Media/Recordings"), directory_input: home().join("Nexora/Media/Recordings").to_string_lossy().into_owned(), target_fps: 60, output_height: 0, bitrate: 8000, mp4: false, low_memory: false, stream: false, url: String::new(), key: String::new() }
    }
}
impl App {
    fn save_scene(&mut self) {
        let desktop_source = if self.desktop_valid { self.sources.get(self.desktop).cloned() } else { None }; let mic_source = if self.mic_valid { self.sources.get(self.mic).cloned() } else { None };
        if let Some(scene) = self.scenes.get_mut(self.scene_index) {
            scene.mode = self.mode;
            if self.desktop_valid { scene.desktop_on = self.desktop_on; scene.desktop_source = desktop_source; }
            if self.mic_valid { scene.mic_on = self.mic_on; scene.mic_source = mic_source; } scene.desktop_volume = self.desktop_volume; scene.mic_volume = self.mic_volume; scene.denoise = self.denoise;
        }
    }
    fn apply_scene(&mut self, index: usize) {
        if let Some(scene) = self.scenes.get(index) {
            self.scene_index = index; self.mode = scene.mode; self.desktop_on = scene.desktop_on; self.mic_on = scene.mic_on; self.scene_name = scene.name.clone();
            if let Some(name) = &scene.desktop_source { if let Some(index) = self.sources.iter().position(|s| s == name) { self.desktop = index; self.desktop_valid = true; } else { self.desktop_on = false; self.desktop_valid = false; self.status = format!("Источник звука не найден и отключён: {name}"); } }
            if let Some(name) = &scene.mic_source { if let Some(index) = self.sources.iter().position(|s| s == name) { self.mic = index; self.mic_valid = true; } else { self.mic_on = false; self.mic_valid = false; self.status = format!("Источник микрофона не найден и отключён: {name}"); } }
            if !self.desktop_valid { self.desktop_on = false; }
            if !self.mic_valid { self.mic_on = false; }
            self.desktop_volume = scene.desktop_volume; self.mic_volume = scene.mic_volume; self.denoise = scene.denoise;
        }
    }
    fn select_scene(&mut self, index: usize) {
        if index < self.scenes.len() { self.save_scene(); self.apply_scene(index); }
    }
    fn stop_preview(&mut self) {
        if let Some(preview) = self.preview.take() {
            let previous = self.preview_retiring.take();
            self.preview_retiring = Some(thread::spawn(move || { drop(preview); if let Some(worker) = previous { let _ = worker.join(); } }));
        }
        self.preview_texture = None;
    }
    fn stop_meter(&mut self, index: usize) {
        if let Some(meter) = self.meters[index].take() {
            let previous = self.retired_meters[index].take();
            self.retired_meters[index] = Some(thread::spawn(move || { drop(meter); if let Some(worker) = previous { let _ = worker.join(); } }));
        }
    }
    fn stop_replay(&mut self) {
        if let Some(replay) = self.replay.take() {
            let previous = self.replay_retiring.take();
            self.replay_retiring = Some(thread::spawn(move || { drop(replay); if let Some(worker) = previous { let _ = worker.join(); } }));
        }
    }
    fn start_preview(&mut self) {
        if self.preview_task.is_some() || self.preview_worker.is_some() || self.preview.is_some() || self.preview_retiring.is_some() { return; }
        let (tx, rx) = mpsc::sync_channel(1); self.preview_task = Some(rx); let cancel = self.shutdown.clone(); let gate = self.wayland_preview_running.clone();
        self.preview_worker = Some(thread::spawn(move || { let _ = tx.send(Preview::start(&cancel, gate)); }));
    }
    fn start(&mut self) {
        if self.start_task.is_some() || self.start_worker.is_some() { return; }
        if self.updating || self.child.is_some() || self.finalizer.is_some() { self.status = "Дождитесь завершения текущей операции.".into(); return; }
        if (self.desktop_on && !self.desktop_valid) || (self.mic_on && !self.mic_valid) {
            self.status = "Выберите доступные аудиоустройства или отключите соответствующие источники.".into(); self.last_error = self.status.clone(); return;
        }
        if env::var_os("WAYLAND_DISPLAY").is_some() && !self.wayland_legacy && self.mode != Mode::Audio && (self.replay.is_some() || self.replay_task.is_some() || self.replay_retiring.is_some()) {
            self.status = "Перед записью через портал остановите отдельный буфер повтора.".into(); return;
        }
        if env::var_os("WAYLAND_DISPLAY").is_some() && self.mode != Mode::Audio {
            if self.preview_task.is_some() || self.preview_worker.is_some() {
                self.status = "Подождите завершения запуска предпросмотра и нажмите запись снова.".into(); return;
            }
            if self.preview.is_some() || self.preview_retiring.is_some() {
                self.pending_recording = true; self.stop_preview();
                self.status = "Подготовка записи: закрывается предпросмотр. Портал может снова запросить разрешение.".into(); return;
            }
        }
        self.last_error.clear();
        let request = RecordingRequest { mode: self.mode, sources: self.sources.clone(), desktop: self.desktop, mic: self.mic,
            desktop_on: self.desktop_on, mic_on: self.mic_on, denoise: self.denoise, desktop_volume: self.desktop_volume, mic_volume: self.mic_volume,
            directory: self.directory.clone(), stream: self.stream, url: self.url.clone(), key: self.key.clone(), target_fps: self.target_fps, output_height: self.output_height, bitrate: self.bitrate, mp4: self.mp4, low_memory: self.low_memory, preview_enabled: self.preview_enabled, wayland_legacy: self.wayland_legacy, cancel: self.shutdown.clone() };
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
        if let Ok(mut error) = self.finalization_error.lock() { *error = None; }
        let force = self.force_finalize.clone(); let forced = self.forced_finalization.clone(); let finalization_error = self.finalization_error.clone();
        let portal_status = self.portal_status.take(); let final_portal = portal_status.clone();
        self.finalizer = Some(thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while child.is_some() || capture.is_some() {
                for (slot, is_capture) in [(&mut child, false), (&mut capture, true)] {
                    if let Some(process) = slot {
                        if force.load(Ordering::Acquire) || Instant::now() >= deadline { forced.store(true, Ordering::Release); terminate(process); *slot = None; }
                        else { match process.try_wait() {
                            Ok(Some(status)) => { if !(if is_capture { expected_capture_exit(status) } else { status.success() }) { if let Ok(mut error) = finalization_error.lock() { *error = Some(format!("Процесс записи завершился с ошибкой: {status}. Проверьте файл и nexora-rec.log.")); } } *slot = None; },
                            Err(e) => { if let Ok(mut error) = finalization_error.lock() { *error = Some(format!("Не удалось дождаться завершения записи: {e}. Проверьте файл.")); } forced.store(true, Ordering::Release); terminate(process); *slot = None; },
                            Ok(None) => {}
                        } }
                    }
                }
                if child.is_some() || capture.is_some() { thread::sleep(Duration::from_millis(50)); }
            }
            if let Some(portal) = final_portal {
                let deadline = Instant::now() + Duration::from_millis(500);
                while !portal.stderr_done.load(Ordering::Acquire) && Instant::now() < deadline { thread::sleep(Duration::from_millis(10)); }
                if let Some(message) = portal.error.lock().ok().and_then(|mut error| error.take()) {
                    if let Ok(mut error) = finalization_error.lock() { *error = Some(format!("{message} Проверьте файл записи.")); }
                }
            }
        }));
        if portal_status.is_some() { self.stop_preview(); }
        self.started = None; self.status = "Запись останавливается; файл завершается.".into();
    }
}
impl Drop for App { fn drop(&mut self) {
    self.shutdown.store(true, Ordering::Release);
    if let Some(worker) = self.scene_save_worker.take() {
        match worker.join() { Ok((snapshot, Ok(()))) => self.scene_last_saved = snapshot, _ => self.scene_error = Some("Ошибка сохранения сцен".into()) }
    }
    if !self.restore_scene && self.scene_error.is_none() {
        self.save_scene(); let snapshot = scene_store::encode(&self.scenes, self.scene_index);
        if snapshot != self.scene_last_saved { let _ = scene_store::save(&self.scene_path, &snapshot, &self.scene_last_saved); }
    }
    for worker in [&mut self.start_worker, &mut self.replay_worker, &mut self.preview_worker, &mut self.devices_worker] {
        if let Some(worker) = worker.take() { let _ = worker.join(); }
    }
    // Drop any completed-but-undelivered capture before leaving the application.
    self.start_task = None; self.replay_task = None; self.preview_task = None; self.devices_task = None;
    if self.child.is_some() { self.stop(); }
    self.stop_preview(); self.stop_replay();
    for index in 0..2 { self.stop_meter(index); }
    // The portal preview reader can wait for the recording process to close stdout.
    // Apply the recording deadline before joining that reader.
    let deadline = Instant::now() + Duration::from_secs(2);
    while self.finalizer.as_ref().map_or(false, |w| !w.is_finished()) && Instant::now() < deadline { thread::sleep(Duration::from_millis(25)); }
    self.force_finalize.store(true, Ordering::Release);
    if let Some(worker) = self.finalizer.take() { let _ = worker.join(); }
    for worker in &mut self.retired_meters { if let Some(worker) = worker.take() { let _ = worker.join(); } }
    if let Some(worker) = self.preview_retiring.take() { let _ = worker.join(); }
    if let Some(worker) = self.replay_retiring.take() { let _ = worker.join(); }
    self.update_stop.store(true, Ordering::Release);
    if let Some(worker) = &self.update_thread { worker.thread().unpark(); }
    self.update_cancel.store(true, Ordering::Release);
    if let Some(worker) = self.update_thread.take() { let _ = worker.join(); }
    if let Some(worker) = self.update_job.take() { let _ = worker.join(); }
} }
impl eframe::App for App {
 fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
    // Drain portal diagnostics before displaying an exit; otherwise a fast preflight
    // failure can race the stderr reader and lose the useful package/error message.
    let raw_child_exited = self.child.as_mut().and_then(|c| c.try_wait().ok().flatten());
    let child_exited = raw_child_exited.filter(|_| self.portal_status.as_ref().map_or(true, |p| p.stderr_done.load(Ordering::Acquire)));
    if let Some(status) = child_exited {
        let error = self.portal_status.as_ref().and_then(|p| p.error.lock().ok().and_then(|mut e| e.take()));
        self.status = error.unwrap_or_else(|| format!("Запись неожиданно завершилась: {status}. Проверьте файл и журнал."));
        self.last_error = self.status.clone();
        self.child = None; self.started = None;
        if self.portal_status.take().is_some() { self.stop_preview(); }
        if let Some(mut capture) = self.capture_child.take() { terminate(&mut capture); }
    }
    if raw_child_exited.is_none() && self.started.is_none() && self.child.is_some() && self.portal_status.as_ref().map_or(false, |p| p.ready.load(Ordering::Acquire)) {
        self.started = Some(Instant::now()); self.status = "Запись запущена".into();
    }
    ctx.request_repaint_after(if self.portal_status.is_some() || self.preview.as_ref().map_or(false, |p| p.child.is_some()) || (self.meters_enabled && self.meters.iter().any(Option::is_some)) { Duration::from_millis(100) } else { Duration::from_secs(1) });
    for worker in [&mut self.start_worker, &mut self.replay_worker, &mut self.preview_worker, &mut self.devices_worker] {
        if worker.as_ref().map_or(false, |h| h.is_finished()) { if let Some(h) = worker.take() { let _ = h.join(); } }
    }
    if self.preview_retiring.as_ref().map_or(false, |h| h.is_finished()) {
        if let Some(h) = self.preview_retiring.take() { let _ = h.join(); }
        if self.pending_recording { self.pending_recording = false; self.start(); }
        else if env::var_os("WAYLAND_DISPLAY").is_none() && self.preview_enabled && !self.updating && self.child.is_none() && self.start_task.is_none() && !self.pending_recording && self.finalizer.is_none() { self.start_preview(); }
    }
    if self.replay_retiring.as_ref().map_or(false, |h| h.is_finished()) { if let Some(h) = self.replay_retiring.take() { let _ = h.join(); } }
    if let Some(task) = &self.devices_task {
        match task.try_recv() {
            Ok(found) => {
                let previous_desktop = if self.desktop_valid { self.sources.get(self.desktop).cloned() } else { None };
                let previous_mic = if self.mic_valid { self.sources.get(self.mic).cloned() } else { None };
                let (desktop, desktop_missing) = select_audio_device(&found, previous_desktop.as_deref(), true);
                let (mic, mic_missing) = select_audio_device(&found, previous_mic.as_deref(), false);
                self.sources = found; self.desktop = desktop; self.mic = mic; self.desktop_valid = !desktop_missing; self.mic_valid = !mic_missing;
                if desktop_missing { self.desktop_on = false; }
                if mic_missing { self.mic_on = false; }
                if desktop_missing || mic_missing { self.status = "Некоторые выбранные аудиоустройства исчезли и отключены. Выберите их заново.".into(); }
                self.devices_task = None;
                if self.restore_scene { self.restore_scene = false; self.apply_scene(self.scene_index); }
            }
            Err(mpsc::TryRecvError::Disconnected) => { self.devices_task = None; if self.restore_scene { self.restore_scene = false; self.apply_scene(self.scene_index); } },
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
            Ok(Ok(mut started)) => { self.child = started.child.take(); self.capture_child = started.capture.take(); self.output = started.output.take(); self.portal_status = started.portal_status.take(); if let Some(preview) = started.preview.take() { self.preview = Some(preview); self.preview_error.clear(); } self.started = if self.portal_status.is_some() { None } else { Some(Instant::now()) }; self.paused = None; self.paused_total = Duration::ZERO; self.output_size = 0; self.status = if self.portal_status.is_some() { "Ожидание разрешения на захват экрана…".into() } else { "Запись запущена".into() }; self.start_task = None; }
            Ok(Err(error)) => { self.last_error = error.clone(); self.status = error; self.start_task = None; }
            Err(mpsc::TryRecvError::Disconnected) => { self.status = "Не удалось подготовить запись: процесс подготовки завершился неожиданно.".into(); self.last_error = self.status.clone(); self.start_task = None; }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    if self.finalizer.as_ref().map_or(false, |worker| worker.is_finished()) {
        if let Some(worker) = self.finalizer.take() { let _ = worker.join(); }
        let error = self.finalization_error.lock().ok().and_then(|mut error| error.take());
        self.status = if self.forced_finalization.load(Ordering::Acquire) { "Процесс завершён принудительно. Проверьте файл записи.".into() } else { error.clone().unwrap_or_else(|| "Запись остановлена. Проверьте воспроизведение файла.".into()) };
        if self.forced_finalization.load(Ordering::Acquire) || error.is_some() { self.last_error = self.status.clone(); }
        self.gallery_refresh = Instant::now() - Duration::from_secs(10);
    }
    if let Some(task) = &self.gallery_task {
        match task.try_recv() {
            Ok(result) => {
                if result.matches(&self.directory, self.gallery_before.as_deref()) { self.gallery = result.files; self.gallery_truncated = result.truncated; }
                else { self.gallery_refresh = Instant::now() - Duration::from_secs(10); }
                self.gallery_task = None;
            }
            Err(mpsc::TryRecvError::Disconnected) => self.gallery_task = None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    if self.gallery_open && self.gallery_task.is_none() && self.gallery_refresh.elapsed() >= Duration::from_secs(10) {
        self.gallery_refresh = Instant::now();
        let (tx, rx) = mpsc::sync_channel(1); let dir = self.directory.clone(); let before = self.gallery_before.clone();
        self.gallery_task = Some(rx);
        thread::spawn(move || {
            let (files, truncated) = scan_gallery(&dir, before.as_deref());
            let _ = tx.send(GalleryResult { directory: dir, before, files, truncated });
        });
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
    for (index, selected, enabled) in [(0, self.desktop, self.desktop_on && self.desktop_valid), (1, self.mic, self.mic_on && self.mic_valid)] {
        if self.retired_meters[index].as_ref().map_or(false, |worker| worker.is_finished()) {
            if let Some(worker) = self.retired_meters[index].take() { let _ = worker.join(); }
        }
        // The portal pipeline provides levels itself. Avoid retaining separate
        // FFmpeg meter processes while its capture is starting or finalizing.
        let portal_transition = env::var_os("WAYLAND_DISPLAY").is_some() && !self.wayland_legacy && self.mode != Mode::Audio
            && (self.pending_recording || self.start_task.is_some() || self.portal_status.is_some() || self.finalizer.is_some());
        let name = if enabled && self.meters_enabled && self.portal_status.is_none() && !portal_transition { self.sources.get(selected).cloned().unwrap_or_default() } else { String::new() };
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
        if self.preview_enabled && env::var_os("WAYLAND_DISPLAY").is_none() { self.start_preview(); }
    }
    let replay_exited = self.replay.as_mut().and_then(|r| r.child.try_wait().ok().flatten());
    if let Some(code) = replay_exited { self.status = format!("Буфер повтора остановлен: {code}. См. nexora-replay.log и nexora-wayland.log в папке записей"); self.stop_replay(); }
    if let Some(preview) = &mut self.preview {
        let frame = preview.frame.lock().ok().and_then(|mut frame| frame.take());
        if let Some(frame) = frame {
            if self.preview_enabled {
                self.preview_frames += 1;
                let image = egui::ColorImage::from_rgba_unmultiplied([640, 360], &frame);
                if let Some(texture) = &mut self.preview_texture { texture.set(image, egui::TextureOptions::LINEAR); }
                else { self.preview_texture = Some(ctx.load_texture("preview", image, egui::TextureOptions::LINEAR)); }
            }
            if let Ok(mut recycled) = preview.recycle.lock() { *recycled = Some(frame); }
        }
        if let Some(message) = preview.error.lock().ok().and_then(|mut e| e.take()) { self.preview_error = message; }
    }
    if self.preview_fps_at.elapsed() >= Duration::from_secs(1) {
        self.preview_fps = self.preview_frames as f32 / self.preview_fps_at.elapsed().as_secs_f32();
        self.preview_frames = 0; self.preview_fps_at = Instant::now();
    }
    let preview_exited = self.preview.as_mut().and_then(|p| p.child.as_mut()).and_then(|c| c.try_wait().ok().flatten());
    if let Some(code) = preview_exited {
        let diagnostics_done = self.preview.as_ref().and_then(|p| p.diagnostics.as_ref()).map_or(true, |worker| worker.is_finished());
        if diagnostics_done {
            if let Some(preview) = &mut self.preview { if let Some(worker) = preview.diagnostics.take() { let _ = worker.join(); } if let Ok(mut error) = preview.error.lock() { if let Some(message) = error.take() { self.preview_error = message; } } }
            if self.preview_error.is_empty() { self.preview_error = format!("Предпросмотр завершён: {code}"); }
            self.preview_enabled = false; self.stop_preview();
        }
    }
    egui::TopBottomPanel::top("top").frame(egui::Frame::none().fill(egui::Color32::from_rgb(27, 33, 45)).inner_margin(egui::Margin::symmetric(14., 4.))).show(ctx, |ui| { ui.add_space(7.); ui.horizontal(|ui| {
        ui.colored_label(egui::Color32::from_rgb(231, 235, 243), egui::RichText::new("NEXORA").strong().size(19.));
        ui.colored_label(egui::Color32::from_rgb(125, 174, 255), egui::RichText::new("REC").strong().size(19.));
        ui.separator(); ui.label(egui::RichText::new("Студия записи").color(egui::Color32::from_rgb(160, 170, 188)));
        ui.separator();
        let (state, color) = if self.paused.is_some() { ("ПАУЗА", egui::Color32::from_rgb(255, 193, 105)) }
            else if self.child.is_some() && self.started.is_none() { ("ПОДГОТОВКА", egui::Color32::from_rgb(255, 193, 105)) }
            else if self.child.is_some() { (if self.stream { "ТРАНСЛЯЦИЯ" } else { "ЗАПИСЬ" }, egui::Color32::from_rgb(255, 111, 133)) }
            else { ("ГОТОВО", egui::Color32::from_rgb(113, 222, 186)) };
        ui.colored_label(color, egui::RichText::new(state).strong());
        if self.update_available.load(Ordering::Relaxed) && !self.updating {
            if ui.button("Обновить NexoraRec").clicked() {
                if self.child.is_some() || self.start_task.is_some() || self.pending_recording || self.finalizer.is_some() || self.replay.is_some() || self.replay_task.is_some() || self.replay_worker.is_some() || self.replay_retiring.is_some() || self.replay_saving.load(Ordering::Acquire) { self.status = "Перед обновлением остановите запись и буфер повтора.".into(); }
                else { self.stop_preview(); for index in 0..2 { self.stop_meter(index); } self.meter_names = [String::new(), String::new()]; self.updating = true; self.update_stop.store(true, Ordering::Release);
                    if let Some(worker) = &self.update_thread { worker.thread().unpark(); }
                    self.update_cancel.store(false, Ordering::Release);
                    self.update_job = Some(run_update(self.source_dir.clone(), self.update_result.clone(), self.update_cancel.clone(), self.update_thread.take())); }
            }
        }
        if self.updating { ui.label("Установка обновления…"); }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Мои записи").clicked() {
                self.gallery_open = true;
                self.gallery_refresh = Instant::now() - Duration::from_secs(10);
            }
        });
    }); ui.add_space(7.); });
    // The canvas remains central; scenes and sources are stacked on the left,
    // while mixer and recording controls sit below it, as in a studio layout.
    egui::SidePanel::left("studio_sources").resizable(true).default_width(280.).min_width(220.).max_width(400.).frame(egui::Frame::none().fill(egui::Color32::from_rgb(26, 32, 43)).inner_margin(egui::Margin::same(12.))).show(ctx, |ui| {
            ui.colored_label(egui::Color32::from_rgb(160, 178, 255), egui::RichText::new("СЦЕНЫ").strong().size(13.));
            egui::ScrollArea::vertical().id_source("scene_controls").max_height((ui.available_height() * 0.43).max(80.)).show(ui, |ui| {
            ui.add_enabled_ui(self.child.is_none() && self.start_task.is_none() && !self.pending_recording && self.finalizer.is_none() && !self.restore_scene, |ui| {
                let mut selected = None;
                for (index, scene) in self.scenes.iter().enumerate() { if ui.selectable_label(index == self.scene_index, &scene.name).clicked() { selected = Some(index); } }
                if let Some(index) = selected { self.select_scene(index); self.confirm_delete_scene = false; }
                if ui.add_enabled(self.scenes.len() < 64, egui::Button::new("Добавить сцену")).clicked() {
                    self.save_scene(); let mut scene = self.scenes[self.scene_index].clone(); scene.name = format!("Сцена {}", self.scenes.len() + 1);
                    self.scenes.push(scene); self.select_scene(self.scenes.len() - 1); self.confirm_delete_scene = false;
                }
                egui::CollapsingHeader::new("Управление сценами").show(ui, |ui| {
                if ui.add_enabled(self.scenes.len() < 64, egui::Button::new("Дублировать сцену")).clicked() {
                    self.save_scene(); let mut scene = self.scenes[self.scene_index].clone();
                    scene.name = format!("{} (копия)", scene.name.chars().take(119).collect::<String>());
                    self.scenes.push(scene); self.select_scene(self.scenes.len() - 1); self.confirm_delete_scene = false;
                }
                if ui.add_enabled(self.scenes.len() > 1, egui::Button::new("Удалить сцену")).clicked() { self.confirm_delete_scene = true; }
                if self.confirm_delete_scene {
                    ui.label(format!("Удалить сцену «{}»?", self.scenes[self.scene_index].name));
                    if ui.button("Подтвердить удаление").clicked() {
                        self.scenes.remove(self.scene_index); self.scene_index = self.scene_index.min(self.scenes.len() - 1);
                        self.apply_scene(self.scene_index); self.confirm_delete_scene = false;
                    }
                    if ui.button("Отмена").clicked() { self.confirm_delete_scene = false; }
                }
                ui.add(egui::TextEdit::singleline(&mut self.scene_name).char_limit(128));
                if ui.button("Переименовать сцену").clicked() {
                    let name = self.scene_name.trim(); if !name.is_empty() { self.scenes[self.scene_index].name = name.to_owned(); } else { self.status = "Введите название сцены.".into(); }
                }
                });
                if let Some(error) = &self.scene_error { ui.colored_label(egui::Color32::YELLOW, error); }
            });
            });
            ui.separator();
            ui.colored_label(egui::Color32::from_rgb(160, 178, 255), egui::RichText::new("ИСТОЧНИКИ").strong().size(13.));
            egui::ScrollArea::vertical().id_source("source_controls").max_height(ui.available_height()).show(ui, |ui| {
                ui.add_enabled_ui(self.child.is_none() && self.start_task.is_none() && !self.pending_recording && self.finalizer.is_none() && !self.updating, |ui| {
            let wayland = env::var_os("WAYLAND_DISPLAY").is_some();
            ui.label(egui::RichText::new("Источник").strong());
            let mode_label = match self.mode {
                Mode::Screen => if wayland && !self.wayland_legacy { "Экран или окно" } else { "Весь экран" },
                Mode::Region => "Область (X11)",
                Mode::Camera => "Экран и веб-камера (X11)",
                Mode::Audio => "Только звук",
            };
            egui::ComboBox::from_id_source("capture_mode").selected_text(mode_label).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.mode, Mode::Screen, if wayland && !self.wayland_legacy { "Экран или окно" } else { "Весь экран" });
                if !wayland {
                    ui.selectable_value(&mut self.mode, Mode::Region, "Область (X11)");
                    ui.selectable_value(&mut self.mode, Mode::Camera, "Экран и веб-камера (X11)");
                }
                ui.selectable_value(&mut self.mode, Mode::Audio, "Только звук");
            });
            if wayland && matches!(self.mode, Mode::Region | Mode::Camera) {
                ui.colored_label(egui::Color32::YELLOW, "Этот источник доступен только в X11. Выберите экран или окно.");
            }
            if !self.preview_error.is_empty() {
                ui.colored_label(egui::Color32::YELLOW, format!("Предпросмотр: {}", self.preview_error));
            }
            egui::CollapsingHeader::new("Предпросмотр и совместимость").show(ui, |ui| {
                if ui.checkbox(&mut self.preview_enabled, "Показывать предпросмотр").changed() {
                    if self.preview_enabled {
                        if !wayland { self.start_preview(); }
                    } else { self.stop_preview(); }
                }
                if wayland {
                    ui.small("Отдельный просмотр запрашивает разрешение. При начале записи экран может потребоваться выбрать снова.");
                    let ready = self.preview.is_none() && self.preview_task.is_none() && self.preview_worker.is_none() && self.preview_retiring.is_none();
                    if ui.add_enabled(ready, egui::Button::new("Открыть предпросмотр")).clicked() {
                        self.preview_enabled = true; self.preview_error.clear(); self.start_preview();
                    }
                    ui.checkbox(&mut self.wayland_legacy, "Совместимость: wf-recorder (не KDE)");
                    if self.wayland_legacy { ui.small("Этот режим обычно не работает в KDE Plasma."); }
                } else { ui.small("Произвольная композиция источников пока не поддерживается."); }
            });
            egui::CollapsingHeader::new("Настройки записи").show(ui, |ui| {
                ui.label("Разрешение");
                egui::ComboBox::from_id_source("resolution").selected_text(match self.output_height { 720 => "1280 × 720", 1080 => "1920 × 1080", 2160 => "3840 × 2160", _ => "Исходное" }).show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.output_height, 0, "Исходное"); ui.selectable_value(&mut self.output_height, 720, "1280 × 720"); ui.selectable_value(&mut self.output_height, 1080, "1920 × 1080"); ui.selectable_value(&mut self.output_height, 2160, "3840 × 2160");
                });
                ui.horizontal(|ui| { ui.label("Частота"); ui.selectable_value(&mut self.target_fps, 30, "30 кадр/с"); ui.selectable_value(&mut self.target_fps, 60, "60 кадр/с"); });
                ui.label("Качество: видеобитрейт");
                egui::ComboBox::from_id_source("bitrate").selected_text(format!("{} Мбит/с", self.bitrate / 1000)).show_ui(ui, |ui| { ui.selectable_value(&mut self.bitrate, 4000, "4 Мбит/с"); ui.selectable_value(&mut self.bitrate, 8000, "8 Мбит/с"); ui.selectable_value(&mut self.bitrate, 16000, "16 Мбит/с"); });
                ui.horizontal(|ui| { ui.label("Формат"); ui.selectable_value(&mut self.mp4, false, "MKV"); ui.selectable_value(&mut self.mp4, true, "MP4"); });
                ui.add_enabled_ui(wayland && !self.wayland_legacy && self.mode != Mode::Audio, |ui| {
                    ui.checkbox(&mut self.low_memory, "Меньше памяти при записи через портал");
                    if self.low_memory { ui.small("Не более 4 потоков кодировщика x264. Экономия зависит от системы; FPS может снизиться."); }
                });
                ui.label("Папка записей"); ui.text_edit_singleline(&mut self.directory_input);
                if ui.button("Применить папку").clicked() {
                    let path = PathBuf::from(self.directory_input.trim());
                    if !path.is_absolute() { self.status = "Укажите абсолютный путь к папке записей.".into(); }
                    else { self.directory = path; self.gallery_before = None; self.gallery.clear(); self.gallery_truncated = false; self.gallery_refresh = Instant::now() - Duration::from_secs(10); }
                }
                ui.small("Портал: программный H.264. X11: VA-API после проверки, иначе программный H.264.");
                if self.wayland_legacy { ui.small("В режиме wf-recorder разрешение и битрейт не настраиваются."); }
            });
                });
            });
    });
    egui::TopBottomPanel::bottom("studio_panels").resizable(true).default_height(235.).min_height(180.).max_height(420.).frame(egui::Frame::none().fill(egui::Color32::from_rgb(26, 32, 43)).inner_margin(egui::Margin::same(12.))).show(ctx, |ui| {
        ui.columns(2, |columns| {
            columns[0].colored_label(egui::Color32::from_rgb(116, 220, 198), egui::RichText::new("МИКШЕР ЗВУКА").strong().size(13.));
            egui::ScrollArea::vertical().id_source("mixer_controls").show(&mut columns[0], |ui| {
                ui.add_enabled_ui(self.child.is_none() && self.start_task.is_none() && !self.pending_recording && self.finalizer.is_none() && !self.updating, |ui| {
            if self.sources.is_empty() && self.devices_task.is_none() {
                ui.colored_label(egui::Color32::from_rgb(255, 193, 105), "Аудиоустройства не найдены. Проверьте PipeWire/PulseAudio и обновите список.");
            }
            ui.checkbox(&mut self.meters_enabled, "Показывать индикаторы звука");
            if ui.add_enabled(self.devices_task.is_none() && self.devices_worker.is_none(), egui::Button::new("Обновить устройства")).clicked() { let (tx, rx) = mpsc::sync_channel(1); self.devices_task = Some(rx); let cancel = self.shutdown.clone(); self.devices_worker = Some(thread::spawn(move || { let _ = tx.send(sources_with_cancel(&cancel)); })); }
            ui.add_enabled_ui(self.desktop_valid, |ui| { ui.checkbox(&mut self.desktop_on, "Системный звук"); });
            egui::ComboBox::from_id_source("desktop").selected_text(if self.desktop_valid { self.sources.get(self.desktop).map(String::as_str).unwrap_or("Выберите устройство") } else { "Выберите устройство" }).show_ui(ui, |ui| { for (i, source) in self.sources.iter().enumerate() { if ui.selectable_label(self.desktop_valid && self.desktop == i, source).clicked() { self.desktop = i; self.desktop_valid = true; } } });
            ui.add(egui::Slider::new(&mut self.desktop_volume, 0.0..=2.0).text("Громкость"));
            meter_ui(ui, self.meters[0].as_ref(), self.desktop_volume, if self.meters_enabled && self.desktop_on { self.portal_status.as_ref().filter(|p| p.desktop_ready.load(Ordering::Acquire)).map(|p| f32::from_bits(p.desktop_peak.load(Ordering::Relaxed))) } else { None });
            ui.add_enabled_ui(self.mic_valid, |ui| { ui.checkbox(&mut self.mic_on, "Микрофон"); });
            egui::ComboBox::from_id_source("mic").selected_text(if self.mic_valid { self.sources.get(self.mic).map(String::as_str).unwrap_or("Выберите устройство") } else { "Выберите устройство" }).show_ui(ui, |ui| { for (i, source) in self.sources.iter().enumerate() { if ui.selectable_label(self.mic_valid && self.mic == i, source).clicked() { self.mic = i; self.mic_valid = true; } } });
            ui.add(egui::Slider::new(&mut self.mic_volume, 0.0..=2.0).text("Громкость"));
            meter_ui(ui, self.meters[1].as_ref(), self.mic_volume, if self.meters_enabled && self.mic_on { self.portal_status.as_ref().filter(|p| p.mic_ready.load(Ordering::Acquire)).map(|p| f32::from_bits(p.mic_peak.load(Ordering::Relaxed))) } else { None });
            ui.checkbox(&mut self.denoise, "Шумоподавление микрофона");
            ui.small("Если подходящее устройство не определилось, выберите его вручную перед включением источника.");
                });
            });
            columns[1].colored_label(egui::Color32::from_rgb(255, 173, 184), egui::RichText::new("УПРАВЛЕНИЕ").strong().size(13.));
            // Keep the primary action visible even when the options below are scrolled.
            columns[1].horizontal(|ui| {
        if self.pending_recording { ui.label("Подготовка: закрывается предыдущий предпросмотр…"); }
        else if self.start_task.is_some() { ui.label("Подготовка записи…"); }
        else if self.finalizer.is_some() { ui.label("Завершение записи…"); }
        else if self.child.is_none() { if ui.add_enabled(!self.updating && self.devices_task.is_none(), egui::Button::new(egui::RichText::new(if self.stream { "Начать трансляцию" } else { "Начать запись" }).strong().color(egui::Color32::WHITE)).fill(egui::Color32::from_rgb(72, 111, 190)).min_size(egui::vec2(180., 36.))).clicked() { self.start(); } }
        else { ui.horizontal(|ui| { if ui.add_enabled(self.portal_status.is_none(), egui::Button::new(if self.paused.is_some() { "Продолжить" } else { "Пауза" })).clicked() { self.toggle_pause(); } if ui.add(egui::Button::new(egui::RichText::new("Остановить").strong().color(egui::Color32::WHITE)).fill(egui::Color32::from_rgb(169, 65, 91))).clicked() { self.stop(); } }); }
            });
            columns[1].add_space(6.);
            egui::ScrollArea::vertical().id_source("record_controls").show(&mut columns[1], |ui| {
        if self.portal_status.is_some() { ui.small("Пауза в записи через портал временно отключена: её синхронизация ещё не проверена."); }
        if self.child.is_none() && !self.last_error.is_empty() {
            ui.colored_label(egui::Color32::from_rgb(255, 150, 150), format!("Ошибка записи: {}", self.last_error));
            ui.small("Подробности: «Диагностика записи» → «Открыть журнал записи». Журнал перезаписывается при следующем запуске.");
        }
        ui.separator();
        egui::CollapsingHeader::new("Трансляция").show(ui, |ui| {
                ui.add_enabled_ui(self.child.is_none() && self.start_task.is_none() && !self.pending_recording && !self.updating, |ui| {
                    ui.add_enabled_ui(env::var_os("WAYLAND_DISPLAY").is_none(), |ui| { ui.checkbox(&mut self.stream, "Трансляция RTMP (X11)"); });
                    if env::var_os("WAYLAND_DISPLAY").is_some() { ui.small("Трансляция на Wayland пока не поддерживается."); }
            if self.stream { ui.label("Адрес RTMP"); ui.text_edit_singleline(&mut self.url); ui.label("Ключ трансляции"); ui.add(egui::TextEdit::singleline(&mut self.key).password(true)); }

                });
        });
        ui.separator();
        egui::CollapsingHeader::new("Диагностика записи").show(ui, |ui| {
            let wayland = env::var_os("WAYLAND_DISPLAY").is_some();
            ui.label(if wayland && !self.wayland_legacy { "Захват: портал KDE / PipeWire; экран или окно выбирается в системном диалоге." } else if wayland { "Захват: совместимость wf-recorder." } else { "Захват: X11 / FFmpeg." });
            ui.label(format!("Разрешение: {}; цель: {} кадр/с", if self.output_height == 0 { "исходное".to_owned() } else { format!("{}p", self.output_height) }, self.target_fps));
            ui.label(if wayland && !self.wayland_legacy { "Кодировщик: программный H.264 (x264). VA-API для портала не проверен." } else { "Кодировщик: выбирается при запуске." });
            if let Some(portal) = &self.portal_status {
                if let Ok(stage) = portal.stage.lock() { ui.label(format!("Проверка: {}", *stage)); }
                if portal.fps_ready.load(Ordering::Acquire) {
                    ui.label(format!("Захват: {:.1}; после кодирования: {:.1} кадр/с", f32::from_bits(portal.input_fps.load(Ordering::Relaxed)), f32::from_bits(portal.fps.load(Ordering::Relaxed))));
                    ui.small(format!("Сброшено ограничителем частоты: {}. Потери в других очередях не измерены; частота буферов не подтверждает уникальность кадров.", portal.rate_dropped.load(Ordering::Relaxed)));
                }
            } else { ui.small("Доступность портала и плагинов проверяется при запуске записи."); }
            ui.label(format!("Предпросмотр: {:.1} кадр/с", self.preview_fps));
            if !self.last_error.is_empty() { ui.colored_label(egui::Color32::YELLOW, format!("Последняя ошибка: {}", self.last_error)); }
            if ui.button("Открыть журнал записи").clicked() {
                let log = self.directory.join("nexora-rec.log");
                if !log.is_file() { self.status = "Журнал записи пока не создан.".into(); }
                else if self.studio_children.len() >= 16 { self.status = "Слишком много открытых внешних приложений.".into(); }
                else { match Command::new("xdg-open").arg(log).spawn() { Ok(child) => self.studio_children.push(child), Err(e) => self.status = format!("Не удалось открыть журнал: {e}") } }
            }
        });
        ui.separator();
        egui::CollapsingHeader::new("Приватность во время трансляции").show(ui, |ui| {
            ui.colored_label(egui::Color32::from_rgb(255, 193, 105), "Скрытие экрана для зрителей пока не поддерживается.");
            ui.label("Не вводите пароли и не открывайте личные данные во время трансляции. Пауза или отключение предпросмотра не гарантируют приватность.");
            ui.label("Чтобы не показывать личные данные, остановите трансляцию до их открытия.");
        });
        ui.separator();
        egui::CollapsingHeader::new("Мгновенный повтор").show(ui, |ui| {
        ui.small("Сохраняются завершённые фрагменты; при изменении фрагмента во время копирования повторите сохранение.");
        ui.horizontal(|ui| { ui.selectable_value(&mut self.replay_seconds, 30, "30 секунд"); ui.selectable_value(&mut self.replay_seconds, 60, "60 секунд"); });
        let portal_replay_unavailable = env::var_os("WAYLAND_DISPLAY").is_some() && !self.wayland_legacy;
        if portal_replay_unavailable { ui.small("Повтор через портал KDE пока недоступен: безопасный буфер видео и звука ещё не реализован."); }
        else if self.portal_status.is_some() { ui.small("Буфер повтора не использует поток портала."); }
        if self.replay_task.is_some() || self.replay_worker.is_some() || self.replay_retiring.is_some() { ui.label("Подготовка или остановка буфера повтора…"); }
        else if self.replay.is_none() {
            if ui.add_enabled(!self.updating && !self.pending_recording && !portal_replay_unavailable && self.devices_task.is_none() && self.portal_status.is_none() && !(env::var_os("WAYLAND_DISPLAY").is_some() && self.start_task.is_some()), egui::Button::new("Включить буфер повтора")).clicked() {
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
        });
                ui.label(&self.status);
            });
        });
    });
    if self.scene_save_worker.as_ref().map_or(false, |worker| worker.is_finished()) {
        if let Some(worker) = self.scene_save_worker.take() {
            match worker.join() { Ok((snapshot, Ok(()))) => self.scene_last_saved = snapshot,
                Ok((_, Err(error))) => self.scene_error = Some(format!("Не удалось сохранить сцены: {error}")),
                Err(_) => self.scene_error = Some("Ошибка сохранения сцен".into()) }
        }
    }
    if !self.restore_scene && self.scene_error.is_none() {
        self.save_scene();
        let snapshot = scene_store::encode(&self.scenes, self.scene_index);
        if snapshot != self.scene_candidate { self.scene_candidate = snapshot.clone(); self.scene_changed_at = Instant::now(); }
        if self.scene_save_worker.is_none() && snapshot != self.scene_last_saved && self.scene_changed_at.elapsed() >= Duration::from_millis(750) {
            let path = self.scene_path.clone(); let expected = self.scene_last_saved.clone();
            self.scene_save_worker = Some(thread::spawn(move || { let result = scene_store::save(&path, &snapshot, &expected); (snapshot, result) }));
        }
    }
    egui::CentralPanel::default().show(ctx, |ui| {
        ui.horizontal(|ui| {
            ui.heading("Предпросмотр");
            ui.label(egui::RichText::new("Рабочая область").color(egui::Color32::from_rgb(145, 155, 173)));
        });
        ui.add_space(6.);
        if self.stream && self.child.is_some() {
            ui.colored_label(egui::Color32::from_rgb(255, 193, 105), "Внимание: экран транслируется. Защитный экран пока недоступен.");
        }
        // Keep the canvas centered and as large as the available space allows,
        // while leaving room for recording status and timing.
        let canvas_height = (ui.available_height() - 75.).max(100.).min(ui.available_width() * 9. / 16.);
        let canvas_width = canvas_height * 16. / 9.;
        ui.vertical_centered(|ui| {
            egui::Frame::none().fill(egui::Color32::from_rgb(10, 13, 20)).rounding(10.).show(ui, |ui| {
                ui.set_min_size(egui::vec2(canvas_width, canvas_height));
                ui.set_max_width(canvas_width);
                if let Some(texture) = &self.preview_texture {
                    ui.add(egui::Image::new(texture).fit_to_exact_size(egui::vec2(canvas_width, canvas_height)));
                } else {
                    ui.add_space((canvas_height * 0.45).max(8.));
                    ui.vertical_centered(|ui| {
                        let hint = if self.mode == Mode::Audio { "Режим записи звука" }
                            else if !self.preview_enabled { "Предпросмотр выключен" }
                            else if self.child.is_some() || self.preview.is_some() || self.preview_task.is_some() || self.start_task.is_some() { "Ожидание изображения…" }
                            else { "Изображение появится во время записи" };
                        ui.label(egui::RichText::new(hint).color(egui::Color32::from_rgb(145, 155, 173)));
                    });
                }
            });
        });
        if self.preview_texture.is_some() { ui.small(format!("Предпросмотр: {:.1} кадр/с", self.preview_fps)); }
        ui.add_space(6.);
        if self.child.is_some() && self.portal_status.is_none() { ui.small("Фактическая частота записи для этого режима недоступна."); }
        if let Some(portal) = &self.portal_status { if self.started.is_some() {
            if portal.fps_ready.load(Ordering::Acquire) { let fps = f32::from_bits(portal.fps.load(Ordering::Relaxed)); ui.label(format!("Запись: {:.1} кадр/с", fps)); if self.paused.is_none() && fps < self.target_fps as f32 * 0.85 { ui.colored_label(egui::Color32::YELLOW, "Частота ниже заданной. Попробуйте снизить разрешение, качество или выбрать 30 кадр/с."); } }
            else { ui.label("Частота записи: измерение…"); }
        } }
        if let Some(started) = self.started { let elapsed = self.paused.map(|p| p.duration_since(started)).unwrap_or_else(|| started.elapsed()).saturating_sub(self.paused_total); let s = elapsed.as_secs(); ui.heading(format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)); if self.output.is_some() { ui.label(format!("Размер: {:.1} МиБ", self.output_size as f64 / 1_048_576.)); } }
        ui.label(&self.status);
    });
    // Keep the recordings library out of the canvas; it is available from
    // the top bar without interrupting a recording.
    let mut gallery_open = self.gallery_open;
    egui::Window::new("Мои записи").open(&mut gallery_open).default_width(620.).default_height(380.).show(ctx, |ui| {
        ui.label(egui::RichText::new("Ваши сохранённые записи").strong().size(18.));
        ui.add_space(4.);
        ui.label(self.directory.display().to_string());
        if ui.button("Открыть папку записей").clicked() {
            if self.studio_children.len() >= 16 { self.status = "Слишком много запущенных внешних приложений.".into(); }
            else { match Command::new("xdg-open").arg(&self.directory).spawn() { Ok(child) => self.studio_children.push(child), Err(e) => self.status = format!("Не удалось открыть папку: {e}") } }
        }
        if self.gallery.is_empty() {
            ui.label(if self.gallery_task.is_some() { "Загружаем записи…" } else { "В этой папке пока нет записей." });
        }
        ui.horizontal(|ui| {
            if self.gallery_before.is_some() && ui.add_enabled(self.gallery_task.is_none(), egui::Button::new("К началу списка")).clicked() { self.gallery_before = None; self.gallery_refresh = Instant::now() - Duration::from_secs(10); }
            if self.gallery_truncated && ui.add_enabled(self.gallery_task.is_none(), egui::Button::new("Следующие записи")).clicked() { self.gallery_before = self.gallery.last().cloned(); self.gallery_refresh = Instant::now() - Duration::from_secs(10); }
        });
            let row_height = ui.spacing().interact_size.y;
            egui::ScrollArea::vertical().max_height(300.).show_rows(ui, row_height, self.gallery.len(), |ui, rows| {
                for path in &self.gallery[rows] { ui.horizontal(|ui| { ui.label(path.file_name().unwrap_or_default().to_string_lossy()); if ui.button("В монтаж (NexoraStudio)").clicked() { if self.studio_children.len() >= 16 { self.status = "Слишком много запущенных экземпляров NexoraStudio.".into(); } else { let local = home().join("Nexora/Bin/nexora-studio"); let result = if local.exists() { Command::new(local).arg(path).spawn() } else { Command::new("nexora-studio").arg(path).spawn() }; match result { Ok(child) => self.studio_children.push(child), Err(e) => self.status = format!("Не удалось открыть NexoraStudio: {e}") } } } }); }
            });
    });
    self.gallery_open = gallery_open;
 }
}
// The window icon is generated in memory; it is available even without an icon theme.
fn window_icon() -> egui::IconData {
    let mut rgba = Vec::with_capacity(64 * 64 * 4);
    for y in 0..64 {
        for x in 0..64 {
            let rounded = (x >= 8 && x < 56) || (y >= 8 && y < 56) || {
                let cx = if x < 8 { 8 } else { 55 }; let cy = if y < 8 { 8 } else { 55 };
                (x - cx) * (x - cx) + (y - cy) * (y - cy) <= 64
            };
            let screen = (10..54).contains(&x) && (14..45).contains(&y);
            let distance = (x - 32) * (x - 32) + (y - 29) * (y - 29);
            let rgb = if distance <= 25 { [255, 228, 233] } else if distance <= 90 { [250, 102, 132] }
                else if screen && (x == 10 || x == 53 || y == 14 || y == 44) { [212, 221, 255] }
                else if screen { [22, 29, 57] } else if (24..40).contains(&x) && (49..52).contains(&y) { [212, 221, 255] }
                else { [70, 82, 180] };
            rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], if rounded { 255 } else { 0 }]);
        }
    }
    egui::IconData { rgba, width: 64, height: 64 }
}
fn main() -> eframe::Result<()> {
    eframe::run_native("NexoraRec", eframe::NativeOptions { viewport: egui::ViewportBuilder::default().with_app_id("nexora-rec").with_icon(window_icon()).with_inner_size([1280., 820.]).with_min_inner_size([900., 600.]), ..Default::default() }, Box::new(|cc| {
        let mut fonts = egui::FontDefinitions::default();
        for path in ["/usr/share/fonts/noto/NotoSans-Regular.ttf", "/usr/share/fonts/TTF/DejaVuSans.ttf", "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"] {
            if let Ok(data) = fs::read(path) { fonts.font_data.insert("cyrillic".into(), egui::FontData::from_owned(data)); fonts.families.get_mut(&egui::FontFamily::Proportional).unwrap().insert(0, "cyrillic".into()); break; }
        }
        egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular); cc.egui_ctx.set_fonts(fonts);
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = egui::Color32::from_rgb(22, 27, 37);
        visuals.window_fill = egui::Color32::from_rgb(30, 36, 48);
        visuals.extreme_bg_color = egui::Color32::from_rgb(14, 18, 26);
        visuals.faint_bg_color = egui::Color32::from_rgb(34, 41, 54);
        visuals.selection.bg_fill = egui::Color32::from_rgb(65, 98, 162);
        visuals.hyperlink_color = egui::Color32::from_rgb(140, 184, 255);
        visuals.widgets.inactive.weak_bg_fill = egui::Color32::from_rgb(39, 47, 61);
        visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(39, 47, 61);
        visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(52, 65, 86);
        visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(52, 65, 86);
        visuals.widgets.active.weak_bg_fill = egui::Color32::from_rgb(66, 94, 143);
        visuals.widgets.active.bg_fill = egui::Color32::from_rgb(66, 94, 143);
        visuals.widgets.inactive.rounding = egui::Rounding::same(6.);
        visuals.widgets.hovered.rounding = egui::Rounding::same(6.);
        visuals.widgets.active.rounding = egui::Rounding::same(6.);
        visuals.widgets.noninteractive.rounding = egui::Rounding::same(6.);
        visuals.window_rounding = egui::Rounding::same(10.);
        visuals.slider_trailing_fill = true;
        cc.egui_ctx.set_visuals(visuals);
        // Use logical points so KDE's display scaling still applies normally.
        let mut style = (*cc.egui_ctx.style()).clone();
        style.text_styles.insert(egui::TextStyle::Heading, egui::FontId::proportional(20.));
        style.text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(16.));
        style.text_styles.insert(egui::TextStyle::Button, egui::FontId::proportional(16.));
        style.text_styles.insert(egui::TextStyle::Small, egui::FontId::proportional(13.));
        style.spacing.interact_size.y = 32.;
        style.spacing.button_padding = egui::vec2(10., 6.);
        style.spacing.item_spacing = egui::vec2(8., 6.);
        cc.egui_ctx.set_style(style);
        Box::<App>::default()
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
struct Preview { child: Option<Child>, worker: Option<thread::JoinHandle<()>>, diagnostics: Option<thread::JoinHandle<()>>, frame: Arc<Mutex<Option<Vec<u8>>>>, recycle: Arc<Mutex<Option<Vec<u8>>>>, stop: Arc<AtomicBool>, error: Arc<Mutex<Option<String>>> }
impl Preview {
    fn start(cancel: &AtomicBool, gate: Arc<AtomicBool>) -> Result<Self, String> {
        let frame = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let recycle = Arc::new(Mutex::new(None));
        let _ = gate;
        if cancel.load(Ordering::Acquire) { return Err("Запуск предпросмотра отменён".into()); }
        let wayland = env::var_os("WAYLAND_DISPLAY").is_some();
        let mut cmd = if wayland {
            let mut cmd = Command::new("python3");
            cmd.args(["-u", "-c", include_str!("portal_capture.py"), "--preview-only"]);
            cmd.stdin(Stdio::piped()).stderr(Stdio::piped()); cmd
        } else {
            let mut cmd = Command::new("ffmpeg"); cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
            x11_input(&mut cmd, "10", cancel)?;
            cmd.args(["-an", "-vf", "scale=640:360", "-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"]);
            cmd.stdin(Stdio::null()).stderr(Stdio::null()); cmd
        };
        let mut child = cmd.stdout(Stdio::piped()).spawn().map_err(|e| format!("Не удалось запустить предпросмотр: {e}"))?;
        let diagnostics = child.stderr.take().map(|stderr| {
            let error = error.clone(); thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if let Some(message) = line.strip_prefix("NEXORA_ERROR:") { if let Ok(mut slot) = error.lock() { *slot = Some(message.to_owned()); } }
                }
            })
        });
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
        Ok(Self { child: Some(child), worker: Some(worker), diagnostics, frame, recycle, stop, error })
    }
}
impl Drop for Preview { fn drop(&mut self) {
    self.stop.store(true, Ordering::Relaxed);
    if let Some(child) = &mut self.child {
        if let Some(mut input) = child.stdin.take() {
            let _ = input.write_all(b"q\n");
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) { break; }
                thread::sleep(Duration::from_millis(25));
            }
        }
        if !matches!(child.try_wait(), Ok(Some(_))) { terminate(child); }
    }
    if let Some(worker) = self.worker.take() { worker.thread().unpark(); let _ = worker.join(); }
    if let Some(worker) = self.diagnostics.take() { let _ = worker.join(); }
} }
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
fn meter_ui(ui: &mut egui::Ui, meter: Option<&Meter>, volume: f32, portal_peak: Option<f32>) {
    let amplitude = if let Some(peak) = portal_peak { peak * volume }
        else if let Some(meter) = meter { meter.peak.load(Ordering::Relaxed) as f32 / 32768. * volume }
        else { ui.small("Индикатор недоступен"); return; };
    let db = if amplitude > 0.00001 { 20. * amplitude.log10() } else { -100. };
    let fraction = ((db + 60.) / 60.).clamp(0., 1.);
    let color = if fraction == 0. { egui::Color32::from_rgb(77, 85, 100) } else if db > -3. { egui::Color32::RED } else if db > -12. { egui::Color32::YELLOW } else { egui::Color32::GREEN };
    ui.add(egui::ProgressBar::new(fraction).fill(color).text(format!("{db:.0} дБ")));
}
struct Replay { child: Child, capture: Option<Child>, dir: PathBuf, lock: Arc<Mutex<()>>, export: Option<thread::JoinHandle<()>>, cancel: Arc<AtomicBool> }
impl Replay {
    fn start(desktop: Option<(&str, f32, bool)>, mic: Option<(&str, f32, bool)>, cancel: &AtomicBool) -> Result<Self, String> {
        let mut cmd = Command::new("ffmpeg"); cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
        let mut capture = if env::var_os("WAYLAND_DISPLAY").is_some() {
            let mut capture = start_wayland_capture(30, &home().join("Nexora/Media/Recordings"), cancel)?;
            let pipe = match capture.stdout.take() { Some(pipe) => pipe, None => { terminate(&mut capture); return Err("Нет потока захвата Wayland".into()); } };
            cmd.stdin(Stdio::from(pipe)).args(["-f", "matroska", "-i", "pipe:0"]);
            Some(capture)
        } else { x11_input(&mut cmd, "30", cancel)?; cmd.stdin(Stdio::null()); None };
        let dir = match make_temporary_dir("nexora_replay") { Ok(dir) => dir, Err(e) => { if let Some(child) = &mut capture { terminate(child); } return Err(e); } };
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
            let outcome = (|| -> Result<PathBuf, String> {
                let work = make_temporary_dir("nexora_export")?;
                let result = (|| -> Result<PathBuf, String> {
                let guard = lock.lock().map_err(|e| e.to_string())?;
                let mut entries: Vec<_> = fs::read_dir(&dir).map_err(|e| e.to_string())?.flatten().filter_map(|e| { let path = e.path(); let meta = e.metadata().ok()?; if path.extension()?.to_str()? != "ts" { return None; } Some((meta.modified().ok()?, path)) }).collect();
                entries.sort_by_key(|x| x.0);
                // The newest segment is still being written and must not be exported.
                entries.pop();
                if entries.is_empty() { return Err("Ещё нет завершённых сегментов повтора.".into()); }
                let start = entries.len().saturating_sub(seconds / 5); let mut list = String::new();
                for (i, (_, path)) in entries[start..].iter().enumerate() {
                    let copy = work.join(format!("{i:02}.ts")); copy_replay_segment(path, &copy, &cancel)?;
                    list.push_str(&format!("file '{i:02}.ts'\n"));
                }
                drop(guard);
                let list_path = work.join("list.txt"); fs::write(&list_path, list).map_err(|e| e.to_string())?;
                fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                let output = reserve_output_path(&target, "Replay", "mp4")?;
                let mut command = Command::new("ffmpeg");
                command.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-f", "concat", "-safe", "0", "-i"]).arg(&list_path).args(["-c", "copy", "-movflags", "+faststart"]).arg(&output).stdout(Stdio::null()).stderr(Stdio::null());
                match run_cancellable(&mut command, &cancel, Duration::from_secs(180)) {
                    Ok(status) if status.success() => {},
                    Ok(status) => return Err(format!("Ошибка объединения сегментов: {status}. Проверьте файл {}", output.display())),
                    Err(error) => return Err(format!("{error}. Проверьте файл {}", output.display())),
                }
                Ok(output)
                })();
                let _ = fs::remove_dir_all(&work);
                result
            })();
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
            let mut status = Command::new("git");
            status.current_dir(&dir).env("GIT_TERMINAL_PROMPT", "0").args(["status", "--porcelain"]);
            let status_result = command_output(&mut status, &stop, Duration::from_secs(30)).map_err(|e| e.to_string())?;
            if !status_result.status.success() || !status_result.stdout.is_empty() { return Err("Обновление отменено: в репозитории есть незакоммиченные изменения или не удалось проверить его состояние.".into()); }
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
        return Err("Композитор не поддерживает захват wf-recorder (wlr-screencopy). В KDE Plasma используйте режим портала PipeWire вместо совместимости wf-recorder.".into());
    }
    let text = String::from_utf8_lossy(&outputs.stdout);
    let output = text.lines().find_map(|line| line.split_once("Name: ").map(|(_, name)| name.split_whitespace().next().unwrap_or(""))).filter(|s| !s.is_empty());
    let mut cmd = Command::new("wf-recorder");
    cmd.args(["-y", "-m", "matroska", "-c", "libx264", "-f", "pipe:1", "-r", &fps.to_string()]);
    if let Some(output) = output { cmd.args(["-o", output]); }
    let log = fs::File::create(logdir.join("nexora-wayland.log")).map_err(|e| e.to_string())?;
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::from(log)).spawn().map_err(|e| format!("Не удалось запустить wf-recorder: {e}"))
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

fn same_segment(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.is_file() && b.is_file() && a.dev() == b.dev() && a.ino() == b.ino() && a.len() == b.len()
        && a.mtime() == b.mtime() && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime() && a.ctime_nsec() == b.ctime_nsec()
}
fn copy_stream_cancellable(source: &mut fs::File, dest: &mut fs::File, cancel: &AtomicBool) -> Result<(), String> {
    let mut buffer = [0u8; 64 * 1024];
    loop {
        if cancel.load(Ordering::Acquire) { return Err("Сохранение повтора отменено".into()); }
        let n = source.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 { return Ok(()); }
        dest.write_all(&buffer[..n]).map_err(|e| e.to_string())?;
    }
}
fn copy_replay_segment(from: &Path, to: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let mut source = fs::File::open(from).map_err(|e| e.to_string())?;
    let before = source.metadata().map_err(|e| e.to_string())?;
    let mut dest = fs::OpenOptions::new().write(true).create_new(true).open(to).map_err(|e| e.to_string())?;
    copy_stream_cancellable(&mut source, &mut dest, cancel)?;
    let after = source.metadata().map_err(|e| e.to_string())?;
    let current = fs::metadata(from).map_err(|_| "Сегмент повтора исчез во время сохранения. Попробуйте ещё раз.".to_owned())?;
    if !same_segment(&before, &after) || !same_segment(&after, &current) {
        return Err("Сегмент повтора изменился во время сохранения. Попробуйте ещё раз.".into());
    }
    Ok(())
}
#[cfg(test)]
fn copy_cancellable(from: &Path, to: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let mut source = fs::File::open(from).map_err(|e| e.to_string())?;
    let mut dest = fs::File::create(to).map_err(|e| e.to_string())?;
    copy_stream_cancellable(&mut source, &mut dest, cancel)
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
    fn reserved_recordings_do_not_overwrite_existing_files() {
        let dir = TestDir::new();
        let first = reserve_recording_path(&dir.0, "mkv").unwrap();
        fs::write(&first, "важная запись".as_bytes()).unwrap();
        let second = reserve_recording_path(&dir.0, "mkv").unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read(first).unwrap(), "важная запись".as_bytes());
        assert!(second.exists());
    }
    #[test]
    fn replay_segment_snapshot_rejects_changed_file_and_copies_stable_file() {
        let dir = TestDir::new(); let source = dir.0.join("segment.ts"); let target = dir.0.join("copy.ts");
        fs::write(&source, b"first").unwrap();
        let before = fs::metadata(&source).unwrap();
        copy_replay_segment(&source, &target, &AtomicBool::new(false)).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
        fs::write(&source, b"second, changed").unwrap();
        let after = fs::metadata(&source).unwrap();
        assert!(!same_segment(&before, &after));
        assert!(same_segment(&after, &fs::metadata(&source).unwrap()));
        assert!(copy_replay_segment(&source, &target, &AtomicBool::new(false)).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"first");
    }
    #[test]
    fn reserved_replay_output_does_not_touch_existing_recording() {
        let dir = TestDir::new();
        let old = dir.0.join("Replay_existing.mp4");
        fs::write(&old, b"original").unwrap();
        let first = reserve_output_path(&dir.0, "Replay", "mp4").unwrap();
        let second = reserve_output_path(&dir.0, "Replay", "mp4").unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read(old).unwrap(), b"original");
    }
    // Opt-in integration test: PATH must contain ffmpeg and this environment variable be set.
    #[test]
    fn replay_export_synthetic_segments() {
        if env::var_os("NEXORA_TEST_FFMPEG").is_none() { return; }
        let dir = TestDir::new();
        let segments = dir.0.join("segments"); fs::create_dir(&segments).unwrap();
        let first = segments.join("000.ts");
        let generated = Command::new("ffmpeg").args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=size=64x64:rate=10", "-t", "1", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-f", "mpegts"]).arg(&first).status().unwrap();
        assert!(generated.success()); fs::copy(&first, segments.join("001.ts")).unwrap();
        let child = Command::new("sleep").arg("30").spawn().unwrap(); let pid = child.id();
        let result = Arc::new(Mutex::new(None)); let busy = Arc::new(AtomicBool::new(false));
        let mut replay = Replay { child, capture: None, dir: segments, lock: Arc::new(Mutex::new(())), export: None, cancel: Arc::new(AtomicBool::new(false)) };
        let target = dir.0.join("output"); replay.save(30, target.clone(), result.clone(), busy.clone());
        replay.export.take().unwrap().join().unwrap();
        assert!(!busy.load(Ordering::Acquire));
        let message = result.lock().unwrap().take().unwrap(); assert!(message.starts_with("Повтор сохранён:"), "{message}");
        let output = fs::read_dir(&target).unwrap().next().unwrap().unwrap().path();
        let decoded = Command::new("ffmpeg").args(["-hide_banner", "-loglevel", "error", "-i"]).arg(output).args(["-f", "null", "-"]).status().unwrap();
        assert!(decoded.success()); drop(replay); assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }
    #[test]
    fn temp_directories_are_unique() {
        let first = make_temporary_dir("nexora_test_owned").unwrap();
        let second = make_temporary_dir("nexora_test_owned").unwrap();
        assert_ne!(first, second);
        assert!(first.is_dir() && second.is_dir());
        fs::remove_dir(first).unwrap(); fs::remove_dir(second).unwrap();
    }
    #[test]
    fn interrupt_is_expected_only_for_capture_shutdown() {
        use std::os::unix::process::ExitStatusExt;
        assert!(expected_capture_exit(std::process::ExitStatus::from_raw(0)));
        assert!(expected_capture_exit(std::process::ExitStatus::from_raw(libc::SIGINT)));
        assert!(expected_capture_exit(std::process::ExitStatus::from_raw((128 + libc::SIGINT) << 8)));
        assert!(!expected_capture_exit(std::process::ExitStatus::from_raw(1 << 8)));
    }
    #[test]
    fn scene_storage_roundtrip_and_invalid_file_preservation() {
        let dir = TestDir::new(); let path = dir.0.join("config/scenes-v1.txt");
        let scenes = vec![Scene { name: "Экран и микрофон".into(), mode: Mode::Screen, desktop_on: true, mic_on: true,
            desktop_source: Some("alsa_output.monitor".into()), mic_source: Some("микрофон".into()), desktop_volume: 0.5, mic_volume: 1.25, denoise: false },
            Scene { name: "Только звук".into(), mode: Mode::Audio, desktop_on: false, mic_on: true,
                desktop_source: None, mic_source: Some("mic".into()), desktop_volume: 1., mic_volume: 2., denoise: true }];
        let text = scene_store::encode(&scenes, 1); scene_store::save(&path, &text, "").unwrap();
        let (loaded, index) = scene_store::load(&path).unwrap().unwrap();
        assert_eq!(scene_store::encode(&loaded, index), text); assert_eq!(index, 1);
        fs::write(&path, "НЕИЗВЕСТНАЯ ВЕРСИЯ").unwrap();
        assert!(scene_store::load(&path).is_err());
        assert!(scene_store::save(&path, &text, &text).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "НЕИЗВЕСТНАЯ ВЕРСИЯ");
        assert!(scene_store::decode("NEXORAREC_SCENES_V1\t0\nff\tscreen\t1\t0\t-\t-\t1\t1\t0\n").is_err());
    }
    #[test]
    fn refreshed_devices_preserve_selection_or_report_missing() {
        let sources = vec!["new.monitor".to_owned(), "microphone".to_owned(), "old.monitor".to_owned()];
        assert_eq!(select_audio_device(&sources, Some("old.monitor"), true), (2, false));
        assert_eq!(select_audio_device(&sources, Some("disconnected"), false), (0, true));
        assert_eq!(select_audio_device(&sources, None, false), (1, false));
        assert_eq!(select_audio_device(&["microphone".to_owned()], None, true), (0, true));
        assert_eq!(select_audio_device(&["speaker.monitor".to_owned()], None, false), (0, true));
        assert_eq!(select_audio_device(&[], None, true), (0, true));
    }
    #[test]
    fn stale_gallery_result_is_not_for_the_new_directory_or_page() {
        let result = GalleryResult { directory: PathBuf::from("/one"), before: Some(PathBuf::from("/one/page")), files: Vec::new(), truncated: false };
        assert!(result.matches(Path::new("/one"), Some(Path::new("/one/page"))));
        assert!(!result.matches(Path::new("/two"), Some(Path::new("/one/page"))));
        assert!(!result.matches(Path::new("/one"), None));
    }
    #[test]
    fn preview_process_receives_quit_and_is_reaped() {
        let dir = TestDir::new(); let marker = dir.0.join("quit");
        let child = Command::new("sh").arg("-c").arg("read line; [ \"$line\" = q ] && printf ok > \"$1\"").arg("sh").arg(&marker)
            .stdin(Stdio::piped()).spawn().unwrap();
        let pid = child.id();
        drop(Preview { child: Some(child), worker: None, diagnostics: None,
            frame: Arc::new(Mutex::new(None)), recycle: Arc::new(Mutex::new(None)),
            stop: Arc::new(AtomicBool::new(false)), error: Arc::new(Mutex::new(None)) });
        assert_eq!(fs::read(&marker).unwrap(), b"ok");
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }
    #[test]
    fn recording_and_meter_children_are_reaped_on_drop() {
        let capture = Command::new("sleep").arg("30").spawn().unwrap();
        let encoder = Command::new("sleep").arg("30").spawn().unwrap();
        let capture_id = capture.id(); let encoder_id = encoder.id();
        let recording = RecordingStart { child: Some(encoder), capture: Some(capture), output: None, preview: None, portal_status: None };
        drop(recording);
        assert!(!Path::new(&format!("/proc/{capture_id}")).exists());
        assert!(!Path::new(&format!("/proc/{encoder_id}")).exists());
        let child = Command::new("sleep").arg("30").spawn().unwrap(); let pid = child.id();
        drop(Meter { child, worker: None, peak: Arc::new(AtomicU32::new(0)) });
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }
    #[test]
    fn window_icon_has_expected_dimensions() {
        let icon = window_icon();
        assert_eq!((icon.width, icon.height, icon.rgba.len()), (64, 64, 64 * 64 * 4));
    }
    #[test]
    fn cancel_reaps_external_command_promptly() {
        let cancel = Arc::new(AtomicBool::new(false)); let worker_stop = cancel.clone();
        let worker = thread::spawn(move || run_cancellable(Command::new("sh").args(["-c", "sleep 30"]), &worker_stop, Duration::from_secs(60)));
        thread::sleep(Duration::from_millis(150)); let now = Instant::now(); cancel.store(true, Ordering::Release);
        assert!(worker.join().unwrap().is_err()); assert!(now.elapsed() < Duration::from_secs(3));
    }
}

// The portal helper runs one GStreamer pipeline and sends bounded RGBA preview
// frames over stdout. Its PipeWire descriptor stays in that process.
fn start_portal_recording(output: &Path, desktop: Option<(&str, f32)>, mic: Option<(&str, f32)>, logdir: &Path, preview_enabled: bool, fps: u32, height: u32, bitrate: u32, mp4: bool, low_memory: bool) -> Result<(Child, Preview, Arc<PortalStatus>), String> {
    if !exists("python3") { return Err("Для захвата через портал нужны python3, python-gobject и плагины GStreamer/PipeWire.".into()); }
    let mut cmd = Command::new("python3");
    cmd.args(["-u", "-c", include_str!("portal_capture.py"), "--output"]).arg(output);
    cmd.args(["--fps", &fps.to_string(), "--height", &height.to_string(), "--bitrate", &bitrate.to_string()]);
    if mp4 { cmd.arg("--mp4"); }
    if low_memory { cmd.arg("--low-memory"); }
    if !preview_enabled { cmd.arg("--no-preview"); }
    if let Some((source, volume)) = desktop { cmd.args(["--desktop", source, "--desktop-volume", &volume.to_string()]); }
    if let Some((source, volume)) = mic { cmd.args(["--mic", source, "--mic-volume", &volume.to_string()]); }
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("Не удалось запустить захват через портал: {e}"))?;
    let stdout = match child.stdout.take() { Some(v) => v, None => { terminate(&mut child); return Err("Нет потока предпросмотра".into()); } };
    let stderr = match child.stderr.take() { Some(v) => v, None => { terminate(&mut child); return Err("Нет журнала захвата".into()); } };
    let log = match fs::File::create(logdir.join("nexora-rec.log")) { Ok(f) => f, Err(e) => { terminate(&mut child); return Err(e.to_string()); } };
    let status = Arc::new(PortalStatus { ready: AtomicBool::new(false), stderr_done: AtomicBool::new(false), fps_ready: AtomicBool::new(false), fps: AtomicU32::new(0f32.to_bits()), input_fps: AtomicU32::new(0f32.to_bits()), rate_dropped: AtomicU64::new(0), stage: Mutex::new("Ожидание запуска".into()), desktop_ready: AtomicBool::new(false), mic_ready: AtomicBool::new(false), desktop_peak: AtomicU32::new(0f32.to_bits()), mic_peak: AtomicU32::new(0f32.to_bits()), error: Mutex::new(None) });
    let status_copy = status.clone();
    thread::spawn(move || {
        let mut log = log;
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            if line == "NEXORA_READY" { status_copy.ready.store(true, Ordering::Release); }
            else if let Some(value) = line.strip_prefix("NEXORA_FPS:") {
                let values: Vec<_> = value.split(':').collect();
                if values.len() == 3 { if let (Ok(fps), Ok(input), Ok(dropped)) = (values[0].parse::<f32>(), values[1].parse::<f32>(), values[2].parse::<u64>()) {
                    status_copy.fps.store(fps.to_bits(), Ordering::Relaxed); status_copy.input_fps.store(input.to_bits(), Ordering::Relaxed); status_copy.rate_dropped.store(dropped, Ordering::Relaxed); status_copy.fps_ready.store(true, Ordering::Release);
                } }
            }
            else if let Some(stage) = line.strip_prefix("NEXORA_STAGE:") { if let Ok(mut current) = status_copy.stage.lock() { *current = stage.to_owned(); } }
            else if let Some(level) = line.strip_prefix("NEXORA_LEVEL:") {
                if let Some((source, value)) = level.split_once(':') { if let Ok(db) = value.parse::<f32>() {
                    let peak = if db.is_finite() { 10f32.powf(db / 20.) } else { 0. };
                    match source { "desktop" => { status_copy.desktop_peak.store(peak.to_bits(), Ordering::Relaxed); status_copy.desktop_ready.store(true, Ordering::Release); }, "mic" => { status_copy.mic_peak.store(peak.to_bits(), Ordering::Relaxed); status_copy.mic_ready.store(true, Ordering::Release); }, _ => {} }
                } }
            }
            else if let Some(error) = line.strip_prefix("NEXORA_ERROR:") { if let Ok(mut slot) = status_copy.error.lock() { *slot = Some(error.to_owned()); } }
            if !line.starts_with("NEXORA_") || line.starts_with("NEXORA_ERROR:") || line.starts_with("NEXORA_STAGE:") { let _ = writeln!(log, "{line}"); }
        }
        status_copy.stderr_done.store(true, Ordering::Release);
    });
    let frame = Arc::new(Mutex::new(None)); let recycle = Arc::new(Mutex::new(None));
    let dest = frame.clone(); let recycled = recycle.clone();
    let worker = thread::spawn(move || {
        let mut stdout = stdout; let mut buffer = vec![0; 640 * 360 * 4];
        loop {
            if stdout.read_exact(&mut buffer).is_err() { break; }
            if let Ok(mut slot) = dest.lock() {
                let previous = slot.replace(buffer);
                buffer = previous.or_else(|| recycled.lock().ok().and_then(|mut r| r.take())).unwrap_or_else(|| vec![0; 640 * 360 * 4]);
            } else { break; }
        }
    });
    let preview = Preview { child: None, worker: Some(worker), diagnostics: None, frame, recycle, stop: Arc::new(AtomicBool::new(false)), error: Arc::new(Mutex::new(None)) };
    Ok((child, preview, status))
}

fn start_wayland_recording(output: &Path, desktop: Option<(&str, f32, bool)>, mic: Option<(&str, f32, bool)>, logdir: &Path, fps: u32, cancel: &AtomicBool) -> Result<(Child, Child), String> {
    let mut capture = start_wayland_capture(fps, logdir, cancel)?;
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
