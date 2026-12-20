use std::{collections::HashSet, env, fs::{self, File, OpenOptions}, io::{self, Read, Write}, path::{Component, Path, PathBuf}, time::{SystemTime, UNIX_EPOCH}};

const HEADER: &str = "NEXORA_ASSETS_V1";
const MAX_INDEX: u64 = 8 * 1024 * 1024;
const LIMIT: usize = 20_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asset {
    pub path: String,
    pub category: String,
    pub tags: String,
    pub favorite: bool,
    pub author: String,
    pub source: String,
    pub license: String,
}

pub fn category(name: &str) -> Option<&'static str> {
    let ext = Path::new(name).extension()?.to_str()?.to_lowercase();
    match ext.as_str() {
        "mp4" | "mkv" | "mov" | "webm" => Some("Видео"),
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" => Some("Изображения"),
        "wav" | "mp3" | "ogg" | "flac" | "m4a" => Some("Звуки"),
        "ttf" | "otf" => Some("Шрифты"),
        "cube" => Some("LUT"),
        _ => None,
    }
}
pub fn preview_supported(path: &str) -> bool {
    matches!(category(path), Some("Видео" | "Изображения" | "Звуки"))
}
fn safe_relative(s: &str) -> bool {
    !s.is_empty() && Path::new(s).components().all(|c| matches!(c, Component::Normal(_)))
}
fn encode(s: &str) -> String { s.as_bytes().iter().map(|b| format!("{b:02x}")).collect() }
fn decode(s: &str) -> io::Result<String> {
    if s.len() % 2 != 0 || s.len() > 32768 || !s.is_ascii() { return Err(invalid("некорректное поле индекса")); }
    let bytes = s.as_bytes().chunks_exact(2).map(|c| {
        let t = std::str::from_utf8(c).map_err(|_| invalid("ошибка кодировки"))?;
        u8::from_str_radix(t, 16).map_err(|_| invalid("ошибка кодировки"))
    }).collect::<io::Result<Vec<_>>>()?;
    String::from_utf8(bytes).map_err(|_| invalid("ошибка UTF-8"))
}
fn invalid(s: &str) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, s) }
fn serialize(items: &[Asset]) -> String {
    let mut out = format!("{HEADER}\n");
    for a in items { out.push_str(&format!("{}\t{}\t{}\t{}\t{}\t{}\t{}\n", encode(&a.path), encode(&a.category), encode(&a.tags), u8::from(a.favorite), encode(&a.author), encode(&a.source), encode(&a.license))); }
    out
}
fn deserialize(text: &str) -> io::Result<Vec<Asset>> {
    let mut lines = text.lines();
    if lines.next() != Some(HEADER) { return Err(invalid("неизвестная версия индекса; файл сохранён без изменений")); }
    let mut items = Vec::new(); let mut seen = HashSet::new();
    for line in lines {
        if items.len() >= LIMIT { return Err(invalid("превышен лимит индекса")); }
        let f: Vec<_> = line.split('\t').collect();
        if f.len() != 7 || !matches!(f[3], "0" | "1") { return Err(invalid("повреждён индекс; файл сохранён без изменений")); }
        let a = Asset { path: decode(f[0])?, category: decode(f[1])?, tags: decode(f[2])?, favorite: f[3] == "1", author: decode(f[4])?, source: decode(f[5])?, license: decode(f[6])? };
        if !safe_relative(&a.path) || !seen.insert(a.path.clone()) { return Err(invalid("некорректный путь или дубликат в индексе")); }
        items.push(a);
    }
    Ok(items)
}
struct Lock(PathBuf);
impl Drop for Lock { fn drop(&mut self) { let _ = fs::remove_file(&self.0); } }
#[derive(Clone)]
pub struct Library { pub root: PathBuf, config: PathBuf }
impl Library {
    pub fn from_env() -> io::Result<Self> {
        let home = env::var_os("HOME").ok_or_else(|| invalid("переменная HOME не задана"))?;
        let home = PathBuf::from(home);
        let config = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(".config")).join("nexora-assets");
        Ok(Self { root: home.join("Nexora/Assets"), config })
    }
    pub fn new(root: PathBuf, config: PathBuf) -> Self { Self { root, config } }
    fn lock(&self) -> io::Result<Lock> {
        fs::create_dir_all(&self.config)?;
        let path = self.config.join("index.lock");
        OpenOptions::new().write(true).create_new(true).open(&path).map_err(|e| io::Error::new(e.kind(), format!("Библиотека занята или осталась блокировка {}: {e}", path.display())))?;
        Ok(Lock(path))
    }
    pub fn load(&self) -> io::Result<Vec<Asset>> {
        let path = self.config.join("index.tsv");
        let mut file = match File::open(path) { Ok(f) => f, Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()), Err(e) => return Err(e) };
        if file.metadata()?.len() > MAX_INDEX { return Err(invalid("индекс слишком велик; файл не изменён")); }
        let mut text = String::new(); file.read_to_string(&mut text)?; deserialize(&text)
    }
    fn save(&self, items: &[Asset]) -> io::Result<()> {
        let content = serialize(items);
        if content.len() as u64 > MAX_INDEX || items.len() > LIMIT { return Err(invalid("индекс слишком велик")); }
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let tmp = self.config.join(format!(".index-{}-{nonce}.tmp", std::process::id()));
        let result = (|| { let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?; f.write_all(content.as_bytes())?; f.sync_all()?; fs::rename(&tmp, self.config.join("index.tsv")) })();
        if result.is_err() { let _ = fs::remove_file(&tmp); }
        result
    }
    pub fn import(&self, src: &Path, author: &str, source: &str, license: &str, tags: &str) -> io::Result<Asset> {
        let _lock = self.lock()?; let mut items = self.load()?;
        let filename = src.file_name().and_then(|v| v.to_str()).ok_or_else(|| invalid("имя файла должно быть в UTF-8"))?;
        let cat = category(filename).ok_or_else(|| invalid("формат файла не поддерживается библиотекой"))?;
        if !src.is_file() { return Err(invalid("выбранный путь не является файлом")); }
        let dir_name = match cat { "Видео" => "Video", "Изображения" => "Images", "Звуки" => "Audio", "Шрифты" => "Fonts", _ => "LUT" };
        let dir = self.root.join(dir_name); fs::create_dir_all(&dir)?;
        let stem = Path::new(filename).file_stem().and_then(|s| s.to_str()).ok_or_else(|| invalid("некорректное имя"))?;
        let ext = Path::new(filename).extension().and_then(|s| s.to_str()).unwrap_or("");
        let mut chosen = None;
        for i in 0..10000 {
            let name = if i == 0 { filename.to_owned() } else { format!("{stem}-{i}.{ext}") };
            let dest = dir.join(&name);
            match OpenOptions::new().write(true).create_new(true).open(&dest) {
                Ok(mut out) => {
                    let copy = (|| { let mut input = File::open(src)?; io::copy(&mut input, &mut out)?; out.sync_all() })();
                    if let Err(e) = copy { drop(out); let _ = fs::remove_file(&dest); return Err(e); }
                    chosen = Some((format!("{dir_name}/{name}"), dest)); break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        let (path, dest) = chosen.ok_or_else(|| invalid("не удалось выбрать свободное имя"))?;
        let asset = Asset { path, category: cat.into(), tags: tags.into(), favorite: false, author: author.into(), source: source.into(), license: license.into() };
        items.push(asset.clone());
        if let Err(e) = self.save(&items) { return Err(io::Error::new(e.kind(), format!("Файл скопирован в {}, но индекс не сохранён: {e}. Файл не удалён.", dest.display()))); }
        Ok(asset)
    }
    pub fn change(&self, path: &str, tags: Option<String>, favorite: Option<bool>, new_category: Option<String>) -> io::Result<()> {
        let _lock = self.lock()?; let mut items = self.load()?;
        let a = items.iter_mut().find(|a| a.path == path).ok_or_else(|| invalid("материал не найден"))?;
        if let Some(tags) = tags { if tags.len() > 1024 { return Err(invalid("слишком длинные теги")); } a.tags = tags; }
        if let Some(f) = favorite { a.favorite = f; }
        if let Some(cat) = new_category { if !matches!(cat.as_str(), "Видео" | "Изображения" | "Звуки" | "Музыка" | "Шрифты" | "LUT") { return Err(invalid("неизвестная категория")); } a.category = cat; }
        self.save(&items)
    }
    pub fn scan(&self) -> io::Result<usize> {
        let _lock = self.lock()?; let mut items = self.load()?; fs::create_dir_all(&self.root)?;
        let mut known: HashSet<String> = items.iter().map(|a| a.path.clone()).collect(); let mut dirs = vec![(self.root.clone(), 0)]; let mut count = 0;
        while let Some((dir, depth)) = dirs.pop() {
            for entry in fs::read_dir(dir)? {
                let e = entry?; let kind = e.file_type()?; if kind.is_symlink() { continue; }
                let path = e.path();
                if kind.is_dir() && depth < 16 { dirs.push((path, depth + 1)); }
                else if kind.is_file() {
                    let rel = match path.strip_prefix(&self.root).ok().and_then(|p| p.to_str()) { Some(s) if safe_relative(s) => s.to_owned(), _ => continue };
                    if let Some(cat) = category(&rel) { if known.insert(rel.clone()) {
                        items.push(Asset { path: rel, category: cat.into(), tags: String::new(), favorite: false, author: String::new(), source: String::new(), license: "Не указана пользователем".into() }); count += 1;
                        if items.len() > LIMIT { return Err(invalid("слишком много материалов; индекс не изменён")); }
                    } }
                }
            }
        }
        self.save(&items)?; Ok(count)
    }
    pub fn resolve(&self, asset: &Asset) -> io::Result<PathBuf> {
        if !safe_relative(&asset.path) { return Err(invalid("некорректный путь")); }
        let root = fs::canonicalize(&self.root)?; let file = fs::canonicalize(self.root.join(&asset.path))?;
        if !file.starts_with(&root) || !file.is_file() { return Err(invalid("файл находится вне библиотеки или недоступен")); }
        Ok(file)
    }
}
pub fn matches(a: &Asset, query: &str) -> bool {
    let all = format!("{} {} {} {} {} {}", a.path, a.category, a.tags, a.author, a.source, a.license).to_lowercase();
    query.to_lowercase().split_whitespace().all(|q| all.contains(q))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sandbox() -> (PathBuf, Library) { let p = env::temp_dir().join(format!("assets-test-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos())); fs::create_dir_all(&p).unwrap(); (p.clone(), Library::new(p.join("Assets"), p.join("config"))) }
    #[test] fn import_favorites_tags_and_no_overwrite() { let (p,l)=sandbox(); let src=p.join("Пример.wav"); fs::write(&src,b"one").unwrap(); let a=l.import(&src,"Автор","источник","CC0","переход").unwrap(); fs::write(&src,b"two").unwrap(); let b=l.import(&src,"","","","другое").unwrap(); assert_ne!(a.path,b.path); assert_eq!(fs::read(l.root.join(&a.path)).unwrap(),b"one"); l.change(&a.path,Some("новый тег".into()),Some(true),Some("Музыка".into())).unwrap(); let loaded=l.load().unwrap(); assert!(loaded[0].favorite && matches(&loaded[0],"НОВЫЙ музыка")); fs::remove_dir_all(p).unwrap(); }
    #[test] fn bad_index_is_not_overwritten() { let (p,l)=sandbox(); fs::create_dir_all(&l.config).unwrap(); let idx=l.config.join("index.tsv"); fs::write(&idx,"bad").unwrap(); let src=p.join("x.wav"); fs::write(&src,b"x").unwrap(); assert!(l.import(&src,"","","","").is_err()); assert_eq!(fs::read_to_string(idx).unwrap(),"bad"); fs::remove_dir_all(p).unwrap(); }
    #[test] fn reject_non_media_and_traversal() { assert_eq!(category("x.exe"),None); assert!(!safe_relative("../x.wav")); assert!(!preview_supported("x.cube")); assert!(preview_supported("x.WAV")); }
    #[test] fn scan_indexes_files_but_not_symlinks() { use std::os::unix::fs::symlink; let(p,l)=sandbox(); fs::create_dir_all(&l.root).unwrap(); fs::write(l.root.join("video.mp4"),b"v").unwrap(); symlink(l.root.join("video.mp4"),l.root.join("link.mp4")).unwrap(); assert_eq!(l.scan().unwrap(),1); assert_eq!(l.scan().unwrap(),0); fs::remove_dir_all(p).unwrap(); }
}
