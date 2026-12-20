use nexora_assets::{matches, preview_supported, Asset, Library};
use std::{env, fs::{self, OpenOptions}, io::{self, Write}, path::Path, process::{Command, Stdio}, time::{SystemTime, UNIX_EPOCH}};

fn dialog(args: &[&str]) -> io::Result<Option<String>> {
    let output = Command::new("kdialog").args(["--icon", "nexora-assets"]).args(args).output().map_err(|e| io::Error::new(e.kind(), format!("Не удалось запустить kdialog: {e}. Установите kdialog для интерфейса KDE.")))?;
    if !output.status.success() { return Ok(None); }
    let value = String::from_utf8(output.stdout).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Ответ диалога не в UTF-8"))?;
    Ok(Some(value.trim_end_matches(['\n', '\r']).to_owned()))
}
fn message(text: &str) -> io::Result<()> { let _ = dialog(&["--title", "NexoraAssets", "--msgbox", text])?; Ok(()) }
fn input(title: &str, value: &str) -> io::Result<Option<String>> { dialog(&["--title", "NexoraAssets", "--inputbox", title, value]) }
fn menu(title: &str, entries: &[(String, String)]) -> io::Result<Option<String>> {
    let mut args = vec!["--title", "NexoraAssets", "--menu", title];
    for (id, label) in entries { args.push(id); args.push(label); }
    dialog(&args)
}
fn known(s: &str) -> &str { if s.is_empty() { "Не указано" } else { s } }
fn browse(lib: &Library, query: &str, cat: Option<&str>, favorites: bool) -> io::Result<()> {
    loop {
        let data = lib.load()?;
        let filtered: Vec<_> = data.iter().filter(|a| matches(a, query) && cat.map_or(true, |c| a.category == c) && (!favorites || a.favorite)).collect();
        if filtered.is_empty() { message("Материалы не найдены. Добавьте файл или проверьте поиск.")?; return Ok(()); }
        let mut entries: Vec<_> = filtered.iter().take(200).enumerate().map(|(i, a)| (i.to_string(), format!("{}{}  ·  {}", if a.favorite { "[Избранное] " } else { "" }, a.path, a.category))).collect();
        if filtered.len() > 200 { entries.push(("more".into(), "Показаны первые 200; уточните поиск".into())); }
        let Some(chosen) = menu("Выберите материал", &entries)? else { return Ok(()); };
        if let Ok(i) = chosen.parse::<usize>() { if let Some(asset) = filtered.get(i) { details(lib, asset)?; } }
    }
}
fn details(lib: &Library, asset: &Asset) -> io::Result<()> {
    loop {
        let data = lib.load()?; let Some(a) = data.iter().find(|a| a.path == asset.path) else { return Ok(()); };
        let info = format!("{}\nКатегория: {}\nТеги: {}\nАвтор: {}\nИсточник: {}\nЛицензия: {}\nПапка: {}", a.path, a.category, known(&a.tags), known(&a.author), known(&a.source), known(&a.license), lib.root.display());
        let mut entries = Vec::new();
        if preview_supported(&a.path) { entries.push(("preview".into(), "Открыть во внешнем просмотрщике".into())); }
        entries.push(("folder".into(), "Открыть папку файла".into()));
        entries.push(("tags".into(), "Изменить теги".into()));
        entries.push(("favorite".into(), if a.favorite { "Убрать из избранного" } else { "Добавить в избранное" }.into()));
        entries.push(("category".into(), "Изменить категорию".into()));
        entries.push(("info".into(), "Путь и сведения для передачи".into()));
        let Some(action) = menu(&info, &entries)? else { return Ok(()); };
        match action.as_str() {
            "preview" => { let path = lib.resolve(a)?; Command::new("xdg-open").arg(path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?; }
            "folder" => { let path = lib.resolve(a)?; let parent = path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Нет папки"))?; Command::new("xdg-open").arg(parent).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?; }
            "tags" => if let Some(tags) = input("Теги через запятую", &a.tags)? { lib.change(&a.path, Some(tags), None, None)?; },
            "favorite" => lib.change(&a.path, None, Some(!a.favorite), None)?,
            "category" => { let cats = ["Видео", "Изображения", "Музыка", "Звуки", "Шрифты", "LUT"]; let choices: Vec<_> = cats.iter().map(|x| (x.to_string(), x.to_string())).collect(); if let Some(cat) = menu("Выберите категорию", &choices)? { lib.change(&a.path, None, None, Some(cat))?; } }
            "info" => { let p = lib.resolve(a)?; message(&format!("{}\n\nИмпортируйте этот файл в редактор через его диалог открытия. Совместимость с NexoraStudio пока не проверена.\n\nАвтор: {}\nИсточник: {}\nЛицензия: {}", p.display(), known(&a.author), known(&a.source), known(&a.license)))?; }
            _ => {}
        }
    }
}
const SAMPLES: [(&str, &[u8], &str, &str); 3] = [
    ("whoosh-fast-medium.wav", include_bytes!("../assets/starter/whoosh-fast-medium.wav"), "переход, свист, звук", "https://github.com/wyzowl/sfx-kit/blob/92780e7ab0cdfb557497a988089c47f46e8c7412/sounds/whooshes/whoosh-fast-medium.wav"),
    ("impact-light-firm.wav", include_bytes!("../assets/starter/impact-light-firm.wav"), "эффект, удар, звук", "https://github.com/wyzowl/sfx-kit/blob/92780e7ab0cdfb557497a988089c47f46e8c7412/sounds/impacts/impact-light-firm.wav"),
    ("click-button-medium.wav", include_bytes!("../assets/starter/click-button-medium.wav"), "эффект, щелчок, звук", "https://github.com/wyzowl/sfx-kit/blob/92780e7ab0cdfb557497a988089c47f46e8c7412/sounds/interface/click-button-medium.wav"),
];
fn seed(lib: &Library) -> io::Result<usize> {
    let mut count = 0;
    for (name, bytes, tags, source) in SAMPLES {
        if lib.load()?.iter().any(|a| a.source == source) { continue; }
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let dir = env::temp_dir().join(format!("nexora-assets-{}-{nonce}", std::process::id()));
        fs::create_dir(&dir)?; let path = dir.join(name);
        let result: io::Result<()> = (|| { let mut f = OpenOptions::new().write(true).create_new(true).open(&path)?; f.write_all(bytes)?; f.sync_all()?; lib.import(&path, "wyzowl / SFX Kit", source, "CC0-1.0", tags)?; Ok(()) })();
        let _ = fs::remove_file(&path); let _ = fs::remove_dir(&dir);
        result?; count += 1;
    }
    Ok(count)
}
fn run_gui(lib: &Library) -> io::Result<()> {
    loop {
        let options = [("all", "Все материалы"), ("search", "Поиск по имени, тегам и автору"), ("categories", "Категории"), ("favorites", "Избранное"), ("effects", "Эффекты (материалы)"), ("transitions", "Переходы (материалы)"), ("import", "Добавить файл"), ("scan", "Найти файлы в папке Assets"), ("seed", "Добавить 3 звуковых материала CC0"), ("folder", "Открыть папку Assets"), ("about", "О программе и NexoraStudio")];
        let options: Vec<_> = options.iter().map(|(a,b)| (a.to_string(),b.to_string())).collect();
        let Some(choice) = menu("Локальная библиотека материалов", &options)? else { return Ok(()); };
        let result: io::Result<()> = (|| { match choice.as_str() {
            "all" => browse(lib, "", None, false)?,
            "search" => if let Some(q) = input("Имя, теги или автор", "")? { browse(lib, &q, None, false)?; },
            "categories" => { let cats = ["Видео", "Изображения", "Музыка", "Звуки", "Шрифты", "LUT"]; let list: Vec<_> = cats.iter().map(|x| (x.to_string(),x.to_string())).collect(); if let Some(c) = menu("Категория", &list)? { browse(lib, "", Some(&c), false)?; } },
            "favorites" => browse(lib, "", None, true)?,
            "effects" | "transitions" => { message("Здесь отображаются материалы с соответствующими тегами. Это не встроенные эффекты редактора; совместимость с NexoraStudio не проверена.")?; browse(lib, if choice == "effects" { "эффект" } else { "переход" }, None, false)?; },
            "import" => if let Some(path) = dialog(&["--title", "Выберите материал", "--getopenfilename"])? {
                if path.is_empty() { return Ok(()); }
                let Some(tags) = input("Теги через запятую (необязательно)", "")? else { return Ok(()); };
                let Some(author) = input("Автор (необязательно)", "")? else { return Ok(()); };
                let Some(source) = input("Источник (необязательно)", "")? else { return Ok(()); };
                let Some(license) = input("Лицензия (если неизвестна, оставьте пустым)", "")? else { return Ok(()); };
                let a = lib.import(Path::new(&path), &author, &source, if license.is_empty() { "Не указана пользователем" } else { &license }, &tags)?; message(&format!("Добавлено: {}", a.path))?;
            },
            "scan" => { let count = lib.scan()?; message(&format!("Добавлено в индекс: {count}"))?; },
            "seed" => { let count = seed(lib)?; message(&format!("Добавлено: {count}. Автор: wyzowl / SFX Kit. Лицензия: CC0-1.0. Это звуки, не плагины редактора."))?; },
            "folder" => { fs::create_dir_all(&lib.root)?; Command::new("xdg-open").arg(&lib.root).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?; },
            "about" => message("NexoraAssets — локальный каталог. Передача через файл: откройте папку и импортируйте материал в редактор. Интерфейс импорта NexoraStudio пока не проверен. Онлайн-поиск не реализован. Просмотр медиа открывается внешними приложениями KDE.")?,
            _ => {}
        } Ok(()) })();
        if let Err(error) = result { message(&format!("Ошибка: {error}"))?; }
    }
}
fn run() -> io::Result<()> {
    let lib = Library::from_env()?; let args: Vec<_> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("--gui") => run_gui(&lib),
        Some("--scan") => { println!("Добавлено: {}", lib.scan()?); Ok(()) },
        Some("--seed") => { println!("Добавлено: {}", seed(&lib)?); Ok(()) },
        Some("--list") => { let q = args.get(1).map(String::as_str).unwrap_or(""); for a in lib.load()?.iter().filter(|a| matches(a,q)) { println!("{}\t{}\t{}\t{}", a.category, a.path, a.tags, if a.favorite { "избранное" } else { "" }); } Ok(()) },
        Some("--import") => { let p = args.get(1).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Укажите путь к файлу"))?; let a = lib.import(Path::new(p), "", "", "Не указана пользователем", "")?; println!("{}", lib.root.join(a.path).display()); Ok(()) },
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "Используйте --gui, --scan, --seed, --list [поиск] или --import ПУТЬ")),
    }
}
fn main() { if let Err(e) = run() { eprintln!("NexoraAssets: {e}"); if env::var_os("DISPLAY").is_some() || env::var_os("WAYLAND_DISPLAY").is_some() { let _ = message(&format!("Ошибка: {e}")); } std::process::exit(1); } }
