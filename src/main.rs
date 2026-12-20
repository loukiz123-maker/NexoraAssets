use eframe::egui;
use std::{env, fs, path::{Path, PathBuf}, process::{Child, Command, Stdio}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}, io::{Read, Write}, sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU32, Ordering}}, thread};

#[derive(PartialEq, Clone, Copy)]
enum Mode { Screen, Region, Camera, Audio }

struct App {
    mode: Mode, sources: Vec<String>, desktop: usize, mic: usize,
    desktop_on: bool, mic_on: bool, denoise: bool, desktop_volume: f32, mic_volume: f32,
    child: Option<Child>, capture_child: Option<Child>, started: Option<Instant>, output: Option<PathBuf>,
    status: String, directory: PathBuf, stream: bool, url: String, key: String,
    paused: Option<Instant>, paused_total: Duration,
    preview: Option<Preview>, preview_texture: Option<egui::TextureHandle>, preview_error: String,
    meters: [Option<Meter>; 2], meter_names: [String; 2],
    replay: Option<Replay>, replay_seconds: usize, replay_result: Arc<Mutex<Option<String>>>,
    update_available: Arc<AtomicBool>, update_result: Arc<Mutex<Option<String>>>, updating: bool,
    source_dir: PathBuf,
}

fn home() -> PathBuf { env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")) }
fn sources() -> Vec<String> {
    Command::new("pactl").args(["list", "sources", "short"]).output().ok()
        .filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).lines()
            .filter_map(|line| line.split('\t').nth(1).map(str::to_owned)).collect()).unwrap_or_default()
}
fn exists(command: &str) -> bool { Command::new("sh").args(["-c", "command -v \"$1\" >/dev/null 2>&1", "sh", command]).status().map(|s| s.success()).unwrap_or(false) }
fn encoder() -> &'static str {
    // A render node and an installed encoder are necessary but do not guarantee a working driver.
    if Path::new("/dev/dri/renderD128").exists() && Command::new("ffmpeg").args(["-hide_banner", "-encoders"]).output().map(|o| String::from_utf8_lossy(&o.stdout).contains("h264_vaapi")).unwrap_or(false) { "h264_vaapi" } else { "libx264" }
}
impl Default for App {
    fn default() -> Self {
        let sources = sources();
        let desktop = sources.iter().position(|s| s.contains(".monitor")).unwrap_or(0);
        let mic = sources.iter().position(|s| !s.contains(".monitor")).unwrap_or(0);
        let source_dir = env::var_os("NEXORAREC_SOURCE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
        let update_available = Arc::new(AtomicBool::new(false));
        start_update_check(source_dir.clone(), update_available.clone());
        let (preview, preview_error) = match Preview::start() { Ok(p) => (Some(p), String::new()), Err(e) => (None, e) };
        Self { preview, preview_texture: None, preview_error, paused: None, paused_total: Duration::ZERO,
            meters: [None, None], meter_names: [String::new(), String::new()], replay: None, replay_seconds: 30,
            replay_result: Arc::new(Mutex::new(None)), update_available, update_result: Arc::new(Mutex::new(None)), updating: false, source_dir,
            mode: Mode::Screen, sources, desktop, mic, capture_child: None, desktop_on: true, mic_on: false, denoise: false, desktop_volume: 1., mic_volume: 1., child: None, started: None, output: None, status: "Готово к работе".into(), directory: home().join("Nexora/Media/Recordings"), stream: false, url: String::new(), key: String::new() }
    }
}
impl App {
    fn start(&mut self) -> Result<(), String> {
        if !exists("ffmpeg") { return Err("Не найден ffmpeg. Установите ffmpeg и повторите попытку.".into()); }
        fs::create_dir_all(&self.directory).map_err(|e| format!("Не удалось создать папку: {e}"))?;
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let output = self.directory.join(format!("Запись-{timestamp}.{}", if self.mode == Mode::Audio { "mka" } else { "mkv" }));
        let wayland = env::var_os("WAYLAND_DISPLAY").is_some();
        if self.mode != Mode::Audio && wayland {
            if self.mode != Mode::Screen || self.stream {
                return Err("В Wayland поддерживается только запись всего экрана без трансляции.".into());
            }
            let desktop = if self.desktop_on { Some((self.sources.get(self.desktop).ok_or("Источник системного звука не найден")?.as_str(), self.desktop_volume, false)) } else { None };
            let mic = if self.mic_on { Some((self.sources.get(self.mic).ok_or("Источник микрофона не найден")?.as_str(), self.mic_volume, self.denoise)) } else { None };
            let (capture, encoder) = start_wayland_recording(&output, desktop, mic, &self.directory)?;
            self.capture_child = Some(capture);
            self.child = Some(encoder);
        } else {
            let mut cmd = Command::new("ffmpeg");
            cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
            let mut inputs = 0;
            if self.mode != Mode::Audio {
                let display = env::var("DISPLAY").map_err(|_| "Не найден DISPLAY для X11".to_owned())?;
                cmd.args(["-f", "x11grab", "-framerate", "60"]);
                if self.mode == Mode::Region {
                    // slop returns an X11 geometry that x11grab can consume.
                    let selection = Command::new("slop").args(["-f", "%x %y %w %h"]).output().map_err(|_| "Для выбора области установите slop".to_owned())?;
                    if !selection.status.success() { return Err("Выбор области отменён".into()); }
                    let text = String::from_utf8_lossy(&selection.stdout); let parts: Vec<_> = text.split_whitespace().collect();
                    if parts.len() != 4 || parts.iter().any(|p| p.parse::<u32>().is_err()) { return Err("Не удалось определить область".into()); }
                    cmd.args(["-video_size", &format!("{}x{}", parts[2], parts[3]), "-i", &format!("{}+{},{}", display, parts[0], parts[1])]);
                } else {
                    let info = Command::new("xrandr").arg("--current").output().map_err(|_| "Для определения размера экрана установите xrandr".to_owned())?;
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
                if encoder() == "h264_vaapi" { cmd.args(["-vaapi_device", "/dev/dri/renderD128", "-vf", "format=nv12,hwupload", "-c:v", "h264_vaapi"]); }
                else { cmd.args(["-c:v", "libx264", "-preset", "ultrafast"]); }
            }
            if !audio.is_empty() { cmd.args(["-map", if audio.len() > 1 { "[aout]" } else { "[a0]" }, "-c:a", "aac", "-b:a", "192k"]); }
            if self.stream {
                if self.mode == Mode::Audio { return Err("Стрим только со screen-видео".into()); }
                if !(self.url.starts_with("rtmp://") || self.url.starts_with("rtmps://")) || self.key.is_empty() { return Err("Укажите RTMP-адрес и ключ трансляции".into()); }
                cmd.args(["-f", "flv", &format!("{}/{}", self.url.trim_end_matches('/'), self.key)]);
            } else { cmd.arg(&output); }
            let log = fs::File::create(self.directory.join("nexora-rec.log")).map_err(|e| e.to_string())?;
            self.child = Some(cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::from(log)).spawn().map_err(|e| format!("Не удалось запустить ffmpeg: {e}"))?);
        }
        self.paused = None; self.paused_total = Duration::ZERO;
        self.started = Some(Instant::now()); self.output = if self.stream { None } else { Some(output) }; self.status = "Запись запущена".into(); Ok(())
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
        if let Some(mut capture) = self.capture_child.take() {
            if self.paused.is_some() { let _ = signal(&capture, "CONT"); }
            let _ = signal(&capture, "INT");
            thread::spawn(move || { let _ = capture.wait(); });
        }
        if let Some(mut child) = self.child.take() {
            if self.paused.take().is_some() { let _ = signal(&child, "CONT"); }
            if let Some(mut input) = child.stdin.take() { use std::io::Write; let _ = input.write_all(b"q\n"); }
            else { let _ = Command::new("kill").args(["-INT", &child.id().to_string()]).status(); }
            // Wait in background so finalization never blocks the interface.
            std::thread::spawn(move || { let _ = child.wait(); });
        }
        self.started = None; self.status = "Запись остановлена. Файл завершается в фоне.".into();
    }
}
impl Drop for App { fn drop(&mut self) { if self.child.is_some() { self.stop(); } } }
impl eframe::App for App {
 fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
    if let Some(child) = &mut self.child { if let Ok(Some(status)) = child.try_wait() { self.status = format!("Процесс завершён: {status}. Подробности: nexora-rec.log в папке записей."); self.child = None; self.started = None; if let Some(mut capture) = self.capture_child.take() { terminate(&mut capture); } } }
    ctx.request_repaint_after(Duration::from_millis(100));
    for (index, selected, enabled) in [(0, self.desktop, self.desktop_on), (1, self.mic, self.mic_on)] {
        let name = if enabled { self.sources.get(selected).cloned().unwrap_or_default() } else { String::new() };
        if let Some(meter) = &mut self.meters[index] {
            if matches!(meter.child.try_wait(), Ok(Some(_))) { self.meters[index] = None; }
        }
        if !self.updating && self.meter_names[index] != name {
            self.meters[index] = None;
            self.meter_names[index] = name.clone();
            if !name.is_empty() { self.meters[index] = Meter::start(&name).ok(); }
        }
    }
    if let Some(message) = self.replay_result.lock().ok().and_then(|mut r| r.take()) { self.status = message; }
    if let Some(message) = self.update_result.lock().ok().and_then(|mut r| r.take()) { self.status = message; self.updating = false; }
    if let Some(replay) = &mut self.replay { if let Ok(Some(code)) = replay.child.try_wait() { self.status = format!("Буфер повтора остановлен: {code}. См. nexora-replay.log и nexora-wayland.log в папке записей"); self.replay = None; } }
    if let Some(preview) = &mut self.preview {
        let frame = preview.frame.lock().ok().and_then(|mut frame| frame.take());
        if let Some(frame) = frame {
            let image = egui::ColorImage::from_rgba_unmultiplied([640, 360], &frame);
            if let Some(texture) = &mut self.preview_texture { texture.set(image, egui::TextureOptions::LINEAR); }
            else { self.preview_texture = Some(ctx.load_texture("preview", image, egui::TextureOptions::LINEAR)); }
        }
        if let Some(message) = preview.error.lock().ok().and_then(|mut e| e.take()) { self.preview_error = message; }
        if let Some(child) = &mut preview.child { if let Ok(Some(code)) = child.try_wait() { self.preview_error = format!("Предпросмотр завершён: {code}"); self.preview = None; self.preview_texture = None; } }
    }
    egui::TopBottomPanel::top("top").show(ctx, |ui| { ui.horizontal(|ui| { ui.heading("NexoraRec"); ui.separator(); ui.label("Запись экрана и звука");
        if self.update_available.load(Ordering::Relaxed) && !self.updating {
            if ui.button("Обновить NexoraRec").clicked() {
                if self.child.is_some() || self.replay.is_some() { self.status = "Перед обновлением остановите запись и буфер повтора.".into(); }
                else { self.preview = None; self.meters = [None, None]; self.meter_names = [String::new(), String::new()]; self.updating = true; run_update(self.source_dir.clone(), self.update_result.clone()); }
            }
        }
        if self.updating { ui.label("Установка обновления…"); }
    }); });
    egui::SidePanel::left("settings").resizable(false).default_width(260.).show(ctx, |ui| {
        ui.add_enabled_ui(self.child.is_none(), |ui| {
            ui.heading("Источник изображения");
            ui.selectable_value(&mut self.mode, Mode::Screen, "Весь экран");
            ui.selectable_value(&mut self.mode, Mode::Region, "Окно / область (X11)");
            ui.selectable_value(&mut self.mode, Mode::Camera, "Экран и веб-камера (X11)");
            ui.selectable_value(&mut self.mode, Mode::Audio, "Только звук");
            ui.separator(); ui.heading("Микшер");
            if ui.button("Обновить устройства").clicked() { self.sources = sources(); self.desktop = self.sources.iter().position(|s| s.contains(".monitor")).unwrap_or(0); self.mic = self.sources.iter().position(|s| !s.contains(".monitor")).unwrap_or(0); }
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
        else { ui.label(if self.preview_error.is_empty() { "Ожидание изображения…" } else { &self.preview_error }); if self.preview.is_none() && ui.button("Повторить предпросмотр").clicked() { match Preview::start() { Ok(p) => { self.preview = Some(p); self.preview_error.clear(); }, Err(e) => self.preview_error = e } } }
        ui.add_space(12.);
        if let Some(started) = self.started { let elapsed = self.paused.map(|p| p.duration_since(started)).unwrap_or_else(|| started.elapsed()).saturating_sub(self.paused_total); let s = elapsed.as_secs(); ui.heading(format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)); if let Some(path) = &self.output { if let Ok(m) = fs::metadata(path) { ui.label(format!("Размер: {:.1} МиБ", m.len() as f64 / 1_048_576.)); } } }
        if self.child.is_none() { if ui.button(if self.stream { "Начать трансляцию" } else { "Начать запись" }).clicked() { if let Err(e) = self.start() { self.status = e; } } }
        else { ui.horizontal(|ui| { if ui.button(if self.paused.is_some() { "Продолжить" } else { "Пауза" }).clicked() { self.toggle_pause(); } if ui.button("Остановить").clicked() { self.stop(); } }); }
        ui.separator(); ui.heading("Мгновенный повтор");
        ui.horizontal(|ui| { ui.selectable_value(&mut self.replay_seconds, 30, "30 секунд"); ui.selectable_value(&mut self.replay_seconds, 60, "60 секунд"); });
        if self.replay.is_none() {
            if ui.button("Включить буфер повтора").clicked() { match Replay::start(if self.desktop_on { self.sources.get(self.desktop).map(|s| (s.as_str(), self.desktop_volume, false)) } else { None }, if self.mic_on { self.sources.get(self.mic).map(|s| (s.as_str(), self.mic_volume, self.denoise)) } else { None }) { Ok(r) => { self.replay = Some(r); self.status = "Буфер повтора запущен; первые готовые сегменты появятся через несколько секунд.".into(); }, Err(e) => self.status = e } }
        } else {
            ui.horizontal(|ui| {
                if ui.button("Сохранить повтор").clicked() { if let Some(replay) = &self.replay { replay.save(self.replay_seconds, self.directory.clone(), self.replay_result.clone()); self.status = "Сохранение повтора…".into(); } }
                if ui.button("Выключить буфер").clicked() { self.replay = None; }
            });
        }
        ui.label(&self.status); ui.separator(); ui.heading("Записи"); ui.label(self.directory.display().to_string());
        egui::ScrollArea::vertical().show(ui, |ui| {
            if let Ok(entries) = fs::read_dir(&self.directory) {
                let mut files: Vec<_> = entries.flatten().map(|e| e.path()).filter(|p| matches!(p.extension().and_then(|s| s.to_str()), Some("mkv" | "mp4" | "mka"))).collect(); files.sort(); files.reverse();
                for path in files { ui.horizontal(|ui| { ui.label(path.file_name().unwrap_or_default().to_string_lossy()); if ui.button("В монтаж (NexoraStudio)").clicked() { let local = home().join("Nexora/Bin/nexora-studio"); let result = if local.exists() { Command::new(local).arg(&path).spawn() } else { Command::new("nexora-studio").arg(&path).spawn() }; if let Err(e) = result { self.status = format!("Не удалось открыть NexoraStudio: {e}"); } } }); }
            }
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
    let status = Command::new("kill").args([&format!("-{name}"), &child.id().to_string()]).status().map_err(|e| e.to_string())?;
    if status.success() { Ok(()) } else { Err(format!("Не удалось отправить сигнал процессу: {status}")) }
}
fn terminate(child: &mut Child) { let _ = child.kill(); let _ = child.wait(); }
fn x11_input(cmd: &mut Command, fps: &str) -> Result<(), String> {
    if env::var_os("WAYLAND_DISPLAY").is_some() { return Err("Захват X11 недоступен в сеансе Wayland. Требуется поддержка портала PipeWire.".into()); }
    let display = env::var("DISPLAY").map_err(|_| "Не найден DISPLAY".to_owned())?;
    let output = Command::new("xrandr").arg("--current").output().map_err(|_| "Установите xrandr".to_owned())?;
    let text = String::from_utf8_lossy(&output.stdout);
    let words: Vec<_> = text.split_whitespace().collect();
    let pos = words.iter().position(|w| *w == "current").ok_or("Не удалось определить размер экрана")?;
    let width = words.get(pos + 1).and_then(|x| x.parse::<u32>().ok()).ok_or("Не удалось определить ширину экрана")?;
    let height = words.get(pos + 3).and_then(|x| x.trim_end_matches(',').parse::<u32>().ok()).ok_or("Не удалось определить высоту экрана")?;
    cmd.args(["-f", "x11grab", "-framerate", fps, "-video_size", &format!("{width}x{height}"), "-i", &display]);
    Ok(())
}
struct Preview { child: Option<Child>, frame: Arc<Mutex<Option<Vec<u8>>>>, stop: Arc<AtomicBool>, error: Arc<Mutex<Option<String>>> }
impl Preview {
    fn start() -> Result<Self, String> {
        let frame = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        if env::var_os("WAYLAND_DISPLAY").is_some() {
            let tools: Vec<&str> = ["spectacle", "grim"].into_iter().filter(|tool| exists(tool)).collect();
            if tools.is_empty() { return Err("Для предпросмотра Wayland установите spectacle или grim.".into()); }
            let dest = frame.clone(); let stopped = stop.clone(); let errors = error.clone();
            thread::spawn(move || {
                let path = env::temp_dir().join(format!("nexora-preview-{}.png", std::process::id()));
                while !stopped.load(Ordering::Relaxed) {
                    let mut success = false;
                    for tool in &tools {
                        let _ = fs::remove_file(&path);
                        let mut command = Command::new(tool);
                        if *tool == "spectacle" { command.args(["-b", "-n", "-f", "-o"]).arg(&path); }
                        else { command.arg(&path); }
                        let child = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
                        if let Ok(mut child) = child {
                            let deadline = Instant::now() + Duration::from_secs(10);
                            loop {
                                if stopped.load(Ordering::Relaxed) || Instant::now() >= deadline { terminate(&mut child); break; }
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
                    if !success { if let Ok(mut e) = errors.lock() { *e = Some("Не удалось получить снимок Wayland. Проверьте разрешение захвата экрана.".into()); } }
                    for _ in 0..10 { if stopped.load(Ordering::Relaxed) { break; } thread::sleep(Duration::from_millis(100)); }
                }
                let _ = fs::remove_file(path);
            });
            return Ok(Self { child: None, frame, stop, error });
        }
        let mut cmd = Command::new("ffmpeg"); cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
        x11_input(&mut cmd, "10")?;
        cmd.args(["-an", "-vf", "scale=640:360", "-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"]);
        let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| format!("Не удалось запустить предпросмотр: {e}"))?;
        let mut stdout = child.stdout.take().ok_or("Нет потока предпросмотра")?;
        let dest = frame.clone();
        thread::spawn(move || loop {
            let mut bytes = vec![0; 640 * 360 * 4];
            if stdout.read_exact(&mut bytes).is_err() { break; }
            if let Ok(mut slot) = dest.lock() { *slot = Some(bytes); } else { break; }
        });
        Ok(Self { child: Some(child), frame, stop, error })
    }
}
impl Drop for Preview { fn drop(&mut self) { self.stop.store(true, Ordering::Relaxed); if let Some(child) = &mut self.child { terminate(child); } } }
struct Meter { child: Child, peak: Arc<AtomicU32> }
impl Meter {
    fn start(source: &str) -> Result<Self, String> {
        let mut child = Command::new("ffmpeg").args(["-hide_banner", "-loglevel", "error", "-nostdin", "-f", "pulse", "-i", source, "-ac", "1", "-ar", "8000", "-f", "s16le", "pipe:1"]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
        let mut stdout = child.stdout.take().ok_or("Нет потока индикатора")?;
        let peak = Arc::new(AtomicU32::new(0)); let value = peak.clone();
        thread::spawn(move || {
            let mut bytes = [0u8; 1600];
            while stdout.read_exact(&mut bytes).is_ok() {
                let max = bytes.chunks_exact(2).map(|s| (i16::from_le_bytes([s[0], s[1]]) as i32).unsigned_abs()).max().unwrap_or(0);
                value.store(max, Ordering::Relaxed);
            }
            value.store(0, Ordering::Relaxed);
        });
        Ok(Self { child, peak })
    }
}
impl Drop for Meter { fn drop(&mut self) { terminate(&mut self.child); } }
fn meter_ui(ui: &mut egui::Ui, meter: Option<&Meter>, volume: f32) {
    let Some(meter) = meter else { ui.small("Индикатор недоступен"); return; };
    let amplitude = meter.peak.load(Ordering::Relaxed) as f32 / 32768. * volume;
    let db = if amplitude > 0.00001 { 20. * amplitude.log10() } else { -100. };
    let fraction = ((db + 60.) / 60.).clamp(0., 1.);
    let color = if db > -3. { egui::Color32::RED } else if db > -12. { egui::Color32::YELLOW } else { egui::Color32::GREEN };
    ui.add(egui::ProgressBar::new(fraction).fill(color).text(format!("{db:.0} дБ")));
}
struct Replay { child: Child, capture: Option<Child>, dir: PathBuf, lock: Arc<Mutex<()>> }
impl Replay {
    fn start(desktop: Option<(&str, f32, bool)>, mic: Option<(&str, f32, bool)>) -> Result<Self, String> {
        let dir = env::temp_dir().join(format!("nexora_replay_{}_{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()));
        let mut cmd = Command::new("ffmpeg"); cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
        let mut capture = if env::var_os("WAYLAND_DISPLAY").is_some() {
            let mut capture = start_wayland_capture(30, &home().join("Nexora/Media/Recordings"))?;
            let pipe = capture.stdout.take().ok_or("Нет потока захвата Wayland")?;
            cmd.stdin(Stdio::from(pipe)).args(["-f", "matroska", "-i", "pipe:0"]);
            Some(capture)
        } else { x11_input(&mut cmd, "30")?; cmd.stdin(Stdio::null()); None };
        if let Err(e) = fs::create_dir_all(&dir) { if let Some(child) = &mut capture { terminate(child); } return Err(e.to_string()); }
        add_mixed_audio(&mut cmd, desktop, mic);
        // Force independently decodable segments and keep more than 60 seconds.
        cmd.args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-force_key_frames", "expr:gte(t,n_forced*5)", "-f", "segment", "-segment_time", "5", "-segment_wrap", "14", "-reset_timestamps", "1"])
            .arg(dir.join("segment_%02d.ts"));
        let logdir = home().join("Nexora/Media/Recordings");
        let log = fs::File::create(logdir.join("nexora-replay.log")).ok();
        cmd.stdout(Stdio::null()).stderr(log.map(Stdio::from).unwrap_or_else(Stdio::null));
        let child = match cmd.spawn() { Ok(child) => child, Err(e) => { if let Some(child) = &mut capture { terminate(child); } let _ = fs::remove_dir_all(&dir); return Err(format!("Не удалось запустить буфер: {e}")); } };
        Ok(Self { child, capture, dir, lock: Arc::new(Mutex::new(())) })
    }
    fn save(&self, seconds: usize, target: PathBuf, result: Arc<Mutex<Option<String>>>) {
        let dir = self.dir.clone(); let lock = self.lock.clone();
        thread::spawn(move || {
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
                    let copy = work.join(format!("{i:02}.ts")); fs::copy(path, &copy).map_err(|e| e.to_string())?;
                    list.push_str(&format!("file '{i:02}.ts'\n"));
                }
                drop(guard);
                let list_path = work.join("list.txt"); fs::write(&list_path, list).map_err(|e| e.to_string())?;
                fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                let name = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
                let output = target.join(format!("Replay_{name}.mp4"));
                let status = Command::new("ffmpeg").args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-f", "concat", "-safe", "0", "-i"]).arg(&list_path).args(["-c", "copy", "-movflags", "+faststart"]).arg(&output).status().map_err(|e| e.to_string())?;
                if !status.success() { let _ = fs::remove_file(&output); return Err(format!("Ошибка объединения сегментов: {status}")); }
                Ok(output)
            })();
            let _ = fs::remove_dir_all(work);
            let message = match outcome { Ok(path) => format!("Повтор сохранён: {}", path.display()), Err(e) => format!("Не удалось сохранить повтор: {e}") };
            if let Ok(mut slot) = result.lock() { *slot = Some(message); }
        });
    }
}
impl Drop for Replay { fn drop(&mut self) { if let Some(capture) = &mut self.capture { terminate(capture); } terminate(&mut self.child); if let Ok(_guard) = self.lock.lock() { let _ = fs::remove_dir_all(&self.dir); } } }

fn git(dir: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    Command::new("git").current_dir(dir).env("GIT_TERMINAL_PROMPT", "0").args(args).output().map_err(|e| format!("Не удалось запустить git: {e}"))
}
fn start_update_check(dir: PathBuf, available: Arc<AtomicBool>) {
    thread::spawn(move || loop {
        if dir.join(".git").exists() {
            if let Ok(fetch) = git(&dir, &["fetch", "--quiet"]) {
                if fetch.status.success() {
                    let head = git(&dir, &["rev-parse", "HEAD"]);
                    let upstream = git(&dir, &["rev-parse", "@{u}"]);
                    let ahead = git(&dir, &["merge-base", "--is-ancestor", "HEAD", "@{u}"]);
                    if let (Ok(head), Ok(upstream), Ok(ahead)) = (head, upstream, ahead) {
                        available.store(head.status.success() && upstream.status.success() && ahead.status.success() && head.stdout != upstream.stdout, Ordering::Relaxed);
                    }
                }
            }
        }
        thread::sleep(Duration::from_secs(15));
    });
}
fn run_update(dir: PathBuf, result: Arc<Mutex<Option<String>>>) {
    thread::spawn(move || {
        let update = (|| -> Result<(), String> {
            let status = git(&dir, &["status", "--porcelain"])?;
            if !status.status.success() || !status.stdout.is_empty() { return Err("Обновление отменено: в репозитории есть незакоммиченные изменения.".into()); }
            let pull = git(&dir, &["pull", "--ff-only"])?;
            if !pull.status.success() { return Err(format!("Не удалось обновить исходники: {}", String::from_utf8_lossy(&pull.stderr))); }
            let build = Command::new("cargo").current_dir(&dir).args(["build", "--release"]).output().map_err(|e| format!("Не удалось запустить cargo: {e}"))?;
            if !build.status.success() { return Err(format!("Ошибка сборки: {}", String::from_utf8_lossy(&build.stderr))); }
            let destination = home().join("Nexora/Bin/nexora-rec");
            let parent = destination.parent().ok_or("Некорректный путь установки")?;
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            let temporary = parent.join(format!(".nexora-rec-{}", std::process::id()));
            fs::copy(dir.join("target/release/nexora-rec"), &temporary).map_err(|e| e.to_string())?;
            if let Err(e) = fs::rename(&temporary, &destination) { let _ = fs::remove_file(&temporary); return Err(e.to_string()); }
            use std::os::unix::process::CommandExt;
            let error = Command::new(destination).current_dir(&dir).exec();
            Err(format!("Не удалось перезапустить приложение: {error}"))
        })();
        if let Err(error) = update { if let Ok(mut slot) = result.lock() { *slot = Some(error); } }
    });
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
fn start_wayland_capture(fps: u32, logdir: &Path) -> Result<Child, String> {
    if !exists("wf-recorder") { return Err("Для этого способа записи Wayland требуется wf-recorder.".into()); }
    fs::create_dir_all(logdir).map_err(|e| e.to_string())?;
    let outputs = Command::new("wf-recorder").arg("-L").output().map_err(|e| e.to_string())?;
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
fn start_wayland_recording(output: &Path, desktop: Option<(&str, f32, bool)>, mic: Option<(&str, f32, bool)>, logdir: &Path) -> Result<(Child, Child), String> {
    let mut capture = start_wayland_capture(60, logdir)?;
    let pipe = capture.stdout.take().ok_or("Нет потока захвата Wayland")?;
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "matroska", "-i", "pipe:0"])
        .stdin(Stdio::from(pipe)).stdout(Stdio::null());
    add_mixed_audio(&mut cmd, desktop, mic);
    cmd.args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"]).arg(output);
    let log = match fs::File::create(logdir.join("nexora-rec.log")) { Ok(log) => log, Err(e) => { terminate(&mut capture); return Err(e.to_string()); } };
    cmd.stderr(Stdio::from(log));
    match cmd.spawn() { Ok(child) => Ok((capture, child)), Err(e) => { terminate(&mut capture); Err(format!("Не удалось запустить ffmpeg: {e}")) } }
}
