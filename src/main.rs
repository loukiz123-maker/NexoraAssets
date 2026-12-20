use eframe::egui;
use std::{env, fs, path::{Path, PathBuf}, process::{Child, Command, Stdio}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};

#[derive(PartialEq, Clone, Copy)]
enum Mode { Screen, Region, Camera, Audio }

struct App {
    mode: Mode, sources: Vec<String>, desktop: usize, mic: usize,
    desktop_on: bool, mic_on: bool, denoise: bool, desktop_volume: f32, mic_volume: f32,
    child: Option<Child>, started: Option<Instant>, output: Option<PathBuf>,
    status: String, directory: PathBuf, stream: bool, url: String, key: String,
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
        Self { mode: Mode::Screen, sources, desktop, mic, desktop_on: true, mic_on: false, denoise: false, desktop_volume: 1., mic_volume: 1., child: None, started: None, output: None, status: "Готово к работе".into(), directory: home().join("Nexora/Media/Recordings"), stream: false, url: String::new(), key: String::new() }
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
            if self.mode != Mode::Screen || self.stream || self.mic_on || self.desktop_volume != 1. || self.denoise {
                return Err("В Wayland пока доступна только запись всего экрана без стрима и обработки звука. Для остальных режимов используйте X11.".into());
            }
            if !exists("wf-recorder") { return Err("Для записи Wayland установите wf-recorder.".into()); }
            let mut cmd = Command::new("wf-recorder");
            cmd.args(["-f"]).arg(&output).args(["-r", "60"]);
            if self.desktop_on {
                let source = self.sources.get(self.desktop).ok_or("Источник системного звука не найден")?;
                cmd.arg(format!("--audio={source}"));
            }
            self.child = Some(cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| format!("Не удалось запустить wf-recorder: {e}"))?);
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
        self.started = Some(Instant::now()); self.output = if self.stream { None } else { Some(output) }; self.status = "Запись запущена".into(); Ok(())
    }
    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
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
    if let Some(child) = &mut self.child { if let Ok(Some(status)) = child.try_wait() { self.status = format!("Процесс завершён: {status}. Подробности: nexora-rec.log в папке записей."); self.child = None; self.started = None; } }
    ctx.request_repaint_after(Duration::from_millis(250));
    egui::TopBottomPanel::top("top").show(ctx, |ui| { ui.horizontal(|ui| { ui.heading("NexoraRec"); ui.separator(); ui.label("Запись экрана и звука"); }); });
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
            ui.checkbox(&mut self.mic_on, "Микрофон");
            egui::ComboBox::from_id_source("mic").selected_text(self.sources.get(self.mic).map(String::as_str).unwrap_or("Нет устройств")).show_ui(ui, |ui| { for (i, source) in self.sources.iter().enumerate() { ui.selectable_value(&mut self.mic, i, source); } });
            ui.add(egui::Slider::new(&mut self.mic_volume, 0.0..=2.0).text("Громкость"));
            ui.checkbox(&mut self.denoise, "Шумоподавление микрофона");
            ui.separator(); ui.checkbox(&mut self.stream, "Трансляция RTMP (X11)");
            if self.stream { ui.label("Адрес RTMP"); ui.text_edit_singleline(&mut self.url); ui.label("Ключ трансляции"); ui.add(egui::TextEdit::singleline(&mut self.key).password(true)); }
        });
    });
    egui::CentralPanel::default().show(ctx, |ui| {
        ui.heading("Студия записи"); ui.label("Предпросмотр пока недоступен."); ui.add_space(12.);
        if let Some(started) = self.started { let s = started.elapsed().as_secs(); ui.heading(format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)); if let Some(path) = &self.output { if let Ok(m) = fs::metadata(path) { ui.label(format!("Размер: {:.1} МиБ", m.len() as f64 / 1_048_576.)); } } }
        if self.child.is_none() { if ui.button(if self.stream { "Начать трансляцию" } else { "Начать запись" }).clicked() { if let Err(e) = self.start() { self.status = e; } } }
        else if ui.button("Остановить").clicked() { self.stop(); }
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
