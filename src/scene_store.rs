//! Versioned, bounded scene storage. Unknown/corrupt files are never overwritten.
use super::{Mode, Scene};
use std::{fs, io::{Read, Write}, path::{Path, PathBuf}, time::{SystemTime, UNIX_EPOCH}};

const LIMIT: u64 = 256 * 1024;
fn hex(s: &str) -> String { s.as_bytes().iter().map(|b| format!("{b:02x}")).collect() }
fn unhex(s: &str) -> Result<String, String> {
    if s.len() % 2 != 0 || s.len() > 8192 || !s.is_ascii() { return Err("Некорректная строка сцены".into()); }
    let bytes = (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i+2], 16)).collect::<Result<Vec<_>, _>>().map_err(|_| "Некорректная строка сцены")?;
    String::from_utf8(bytes).map_err(|_| "Некорректная кодировка сцены".into())
}
fn opt(s: &Option<String>) -> String { s.as_deref().map(hex).unwrap_or_else(|| "-".into()) }
fn parse_opt(s: &str) -> Result<Option<String>, String> { if s == "-" { Ok(None) } else { Ok(Some(unhex(s)?)) } }
pub fn encode(scenes: &[Scene], selected: usize) -> String {
    let mut out = format!("NEXORAREC_SCENES_V1\t{selected}\n");
    for s in scenes {
        let mode = match s.mode { Mode::Screen => "screen", Mode::Region => "region", Mode::Camera => "camera", Mode::Audio => "audio" };
        out.push_str(&format!("{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n", hex(&s.name), mode,
            u8::from(s.desktop_on), u8::from(s.mic_on), opt(&s.desktop_source), opt(&s.mic_source),
            s.desktop_volume, s.mic_volume, u8::from(s.denoise)));
    }
    out
}
pub fn decode(text: &str) -> Result<(Vec<Scene>, usize), String> {
    let mut lines = text.lines();
    let (version, selected) = lines.next().and_then(|s| s.split_once('\t')).ok_or("Неизвестный формат сцен")?;
    if version != "NEXORAREC_SCENES_V1" { return Err("Неизвестная версия файла сцен".into()); }
    let selected = selected.parse::<usize>().map_err(|_| "Некорректный номер сцены")?;
    let mut scenes = Vec::new();
    for line in lines {
        if scenes.len() >= 64 { return Err("Слишком много сцен".into()); }
        let f: Vec<_> = line.split('\t').collect(); if f.len() != 9 { return Err("Некорректная запись сцены".into()); }
        let name = unhex(f[0])?; if name.trim().is_empty() || name.chars().count() > 128 { return Err("Некорректное имя сцены".into()); }
        let mode = match f[1] { "screen" => Mode::Screen, "region" => Mode::Region, "camera" => Mode::Camera, "audio" => Mode::Audio, _ => return Err("Неизвестный источник".into()) };
        let boolean = |v| match v { "0" => Ok(false), "1" => Ok(true), _ => Err("Некорректный переключатель") };
        let volume = |v: &str| -> Result<f32, String> { let n = v.parse::<f32>().map_err(|_| "Некорректная громкость")?; if n.is_finite() && (0.0..=2.0).contains(&n) { Ok(n) } else { Err("Некорректная громкость".into()) } };
        let desktop_source = parse_opt(f[4])?; let mic_source = parse_opt(f[5])?;
        if desktop_source.as_ref().map_or(false, |s| s.len() > 2048) || mic_source.as_ref().map_or(false, |s| s.len() > 2048) { return Err("Слишком длинное имя устройства".into()); }
        scenes.push(Scene { name, mode, desktop_on: boolean(f[2])?, mic_on: boolean(f[3])?, desktop_source, mic_source, desktop_volume: volume(f[6])?, mic_volume: volume(f[7])?, denoise: boolean(f[8])? });
    }
    if scenes.is_empty() || selected >= scenes.len() { return Err("Не найдена выбранная сцена".into()); }
    Ok((scenes, selected))
}
pub fn load(path: &Path) -> Result<Option<(Vec<Scene>, usize)>, String> {
    let file = match fs::File::open(path) { Ok(file) => file, Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None), Err(e) => return Err(e.to_string()) };
    let mut bytes = Vec::new(); file.take(LIMIT + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > LIMIT { return Err("Файл сцен слишком велик".into()); }
    let text = std::str::from_utf8(&bytes).map_err(|_| "Некорректная кодировка файла сцен")?;
    decode(text).map(Some)
}
pub fn save(path: &Path, text: &str, expected: &str) -> Result<(), String> {
    if text.len() as u64 > LIMIT { return Err("Файл сцен слишком велик".into()); }
    let dir = path.parent().ok_or("Некорректный путь сцен")?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    // Refuse to overwrite a file modified by another instance or another program.
    match fs::File::open(path) {
        Ok(file) => {
            let mut current = Vec::new();
            file.take(LIMIT + 1).read_to_end(&mut current).map_err(|e| format!("Не удалось проверить файл сцен: {e}"))?;
            if current.len() as u64 > LIMIT || current != expected.as_bytes() { return Err("Файл сцен изменён извне; перезапись отменена".into()); }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && expected.is_empty() => {},
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("Файл сцен был удалён извне; перезапись отменена".into()),
        Err(e) => return Err(format!("Не удалось проверить файл сцен: {e}")),
    }
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let temp: PathBuf = dir.join(format!(".scenes-{}-{stamp}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temp).map_err(|e| e.to_string())?;
    let result = (|| { file.write_all(text.as_bytes())?; file.sync_all()?; fs::rename(&temp, path)?; Ok::<(), std::io::Error>(()) })();
    if result.is_err() { let _ = fs::remove_file(&temp); }
    result.map_err(|e| e.to_string())
}
