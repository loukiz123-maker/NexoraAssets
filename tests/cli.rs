use std::{env,fs,path::PathBuf,process::Command,time::{SystemTime, UNIX_EPOCH}};
struct Sandbox(PathBuf);
impl Sandbox { fn new() -> Self { let p=env::temp_dir().join(format!("assets-cli-{}-{}",std::process::id(),SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));fs::create_dir(&p).unwrap();Self(p) } fn run(&self,args:&[&str])->std::process::Output {Command::new(env!("CARGO_BIN_EXE_nexora-assets")).env("HOME",&self.0).env("XDG_CONFIG_HOME",self.0.join("config")).args(args).output().unwrap()} }
impl Drop for Sandbox {fn drop(&mut self){let _=fs::remove_dir_all(&self.0);}}
#[test] fn seed_and_search_are_idempotent() {
 let s=Sandbox::new(); let first=s.run(&["--seed"]); assert!(first.status.success(),"{}",String::from_utf8_lossy(&first.stderr)); assert!(String::from_utf8_lossy(&first.stdout).contains('3'));
 let second=s.run(&["--seed"]);assert!(second.status.success());assert!(String::from_utf8_lossy(&second.stdout).contains('0'));
 let result=s.run(&["--list","переход"]);assert!(result.status.success());assert!(String::from_utf8_lossy(&result.stdout).contains("whoosh-fast-medium.wav"));
 let path=s.0.join("Nexora/Assets/Audio/whoosh-fast-medium.wav");assert!(path.is_file());
}
#[test] fn cli_rejects_program_and_preserves_source() {
 let s=Sandbox::new();let source=s.0.join("not-media.exe");fs::write(&source,b"not an asset").unwrap();let result=s.run(&["--import",source.to_str().unwrap()]);assert!(!result.status.success());assert_eq!(fs::read(source).unwrap(),b"not an asset");
}
#[test] fn scan_finds_existing_files_without_copying() {
 let s=Sandbox::new();let root=s.0.join("Nexora/Assets");fs::create_dir_all(&root).unwrap();fs::write(root.join("клип.mp4"),b"video").unwrap();let result=s.run(&["--scan"]);assert!(result.status.success());assert!(String::from_utf8_lossy(&s.run(&["--list","клип"]).stdout).contains("клип.mp4"));assert_eq!(fs::read(root.join("клип.mp4")).unwrap(),b"video");
}
