#![windows_subsystem = "windows"]

use eframe::egui;
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

const ORG: &str = "The-Bygone-Team";
const KEEP: &str = "newest/plugins/";

struct Mod {
    label: &'static str,
    name: &'static str,
    asset_repo: &'static str,
    code_repo: &'static str,
    dll: &'static str,
}

const MODS: [Mod; 2] = [
    Mod { label: "RE", name: "reclaimingentropy", asset_repo: "RE-assets", code_repo: "RE-Code", dll: "Mother.dll" },
    Mod { label: "UI", name: "ui", asset_repo: "UI-Assets", code_repo: "UI-Code", dll: "UIStuff.dll" },
];

const BOXES: [(&str, &str); 4] =
    [("RE assets", "RE-assets"), ("RE code", "RE-Code"), ("UI assets", "UI-Assets"), ("UI code", "UI-Code")];

const WORKERS: usize = 8;

type Res<T> = Result<T, String>;

fn is_plugin_dll(rel: &str) -> bool {
    let rel = rel.to_lowercase();
    rel.starts_with(KEEP) && rel.ends_with(".dll")
}

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        let mut b = ureq::AgentBuilder::new()
            .user_agent("REUpdater")
            .max_idle_connections(2 * WORKERS)
            .max_idle_connections_per_host(WORKERS);
        if let Ok(tls) = native_tls::TlsConnector::new() {
            b = b.tls_connector(Arc::new(tls));
        }
        b.build()
    })
}

fn get(url: &str, not_found: &str) -> Res<ureq::Response> {
    match agent().get(url).call() {
        Ok(r) => Ok(r),
        Err(ureq::Error::Status(404, _)) => Err(not_found.to_string()),
        Err(ureq::Error::Status(403, _)) | Err(ureq::Error::Status(429, _)) => {
            Err("GitHub's hourly limit was reached. Wait a while and try again.".into())
        }
        Err(ureq::Error::Status(code, _)) => Err(format!("GitHub answered with error {code}.")),
        Err(e) => Err(format!("Couldn't reach GitHub: {e}")),
    }
}

fn bytes(r: ureq::Response) -> Res<Vec<u8>> {
    let mut v = Vec::new();
    r.into_reader().read_to_end(&mut v).map_err(|e| e.to_string())?;
    Ok(v)
}

fn branches(repo: &str) -> Res<HashMap<String, String>> {
    let url = format!("https://github.com/{ORG}/{repo}.git/info/refs?service=git-upload-pack");
    let raw = bytes(get(&url, &format!("Repository {repo} was not found."))?)?;
    let text = String::from_utf8_lossy(&raw);
    let mut map = HashMap::new();
    for line in text.split('\n') {
        if let Some(i) = line.find(" refs/heads/") {
            if i >= 40 && line.is_char_boundary(i - 40) {
                let name = line[i + 12..].split('\0').next().unwrap_or("").trim();
                map.insert(name.to_string(), line[i - 40..i].to_string());
            }
        }
    }
    Ok(map)
}

fn api(path: &str, not_found: &str) -> Res<Value> {
    get(&format!("https://api.github.com/repos/{ORG}/{path}"), not_found)?
        .into_json()
        .map_err(|e| e.to_string())
}

struct Entry {
    rel: String,
    sha: String,
    size: u64,
}

fn tree(m: &Mod, sha: &str) -> Res<Vec<Entry>> {
    let t = api(&format!("{}/git/trees/{sha}?recursive=1", m.asset_repo), &format!("Couldn't read {}.", m.asset_repo))?;
    if t["truncated"].as_bool() == Some(true) {
        return Err(format!("{} has too many files for one listing. Tell a programmer.", m.asset_repo));
    }
    let prefix = format!("{}/", m.name);
    let mut list = Vec::new();
    for e in t["tree"].as_array().ok_or("Unexpected answer from GitHub.")? {
        let path = e["path"].as_str().unwrap_or("");
        if e["type"] == "blob" && path.starts_with(&prefix) && !is_plugin_dll(&path[prefix.len()..]) {
            list.push(Entry {
                rel: path[prefix.len()..].to_string(),
                sha: e["sha"].as_str().unwrap_or("").to_string(),
                size: e["size"].as_u64().unwrap_or(0),
            });
        }
    }
    Ok(list)
}

fn get_dll(m: &Mod, branch: &str) -> Res<(String, Vec<u8>)> {
    let tag = url_encode(&format!("build-{}", branch.replace('/', "-")));
    let direct = format!("https://github.com/{ORG}/{}/releases/download/{tag}/{}", m.code_repo, m.dll);
    if let Ok(r) = agent().get(&direct).call() {
        return Ok((m.dll.to_string(), bytes(r)?));
    }
    let none = format!("There is no test build of {} code branch '{branch}' yet.", m.label);
    let release = api(&format!("{}/releases/tags/{tag}", m.code_repo), &none)?;
    let wanted = format!("{}/{KEEP}", m.name);
    for asset in release["assets"].as_array().ok_or(&none)? {
        let url = asset["browser_download_url"].as_str().unwrap_or("");
        if !url.to_lowercase().ends_with(".zip") {
            continue;
        }
        let data = bytes(get(url, &none)?)?;
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(data)).map_err(|e| e.to_string())?;
        for i in 0..zip.len() {
            let mut f = zip.by_index(i).map_err(|e| e.to_string())?;
            let full = f.name().replace('\\', "/");
            if full.starts_with(&wanted) && full.ends_with(".dll") {
                let mut out = Vec::new();
                f.read_to_end(&mut out).map_err(|e| e.to_string())?;
                return Ok((full[wanted.len()..].to_string(), out));
            }
        }
    }
    Err(format!("The test build of {} code branch '{branch}' has no DLL in it.", m.label))
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn git_sha(file: &Path) -> Option<String> {
    let mut f = fs::File::open(file).ok()?;
    let mut h = Sha1::new();
    h.update(format!("blob {}\0", f.metadata().ok()?.len()));
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Some(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn up_to_date(dir: &Path, e: &Entry) -> bool {
    let file = dir.join(&e.rel);
    fs::metadata(&file).map(|m| m.is_file() && m.len() == e.size).unwrap_or(false)
        && git_sha(&file).as_deref() == Some(e.sha.as_str())
}

fn all_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(read) = fs::read_dir(dir) {
        for item in read.flatten() {
            let p = item.path();
            if p.is_dir() {
                all_files(&p, out);
            } else {
                out.push(p);
            }
        }
    }
}

fn remove_empty_dirs(dir: &Path) {
    if let Ok(read) = fs::read_dir(dir) {
        for item in read.flatten() {
            let p = item.path();
            if p.is_dir() {
                remove_empty_dirs(&p);
                let _ = fs::remove_dir(&p);
            }
        }
    }
}

fn delete_extras(dir: &Path, entries: &[Entry]) -> Res<usize> {
    let wanted: HashSet<String> = entries.iter().map(|e| e.rel.to_lowercase()).collect();
    let mut files = Vec::new();
    all_files(dir, &mut files);
    let mut removed = 0;
    for file in files {
        let rel = file.strip_prefix(dir).unwrap_or(&file).to_string_lossy().replace('\\', "/").to_lowercase();
        if wanted.contains(&rel) || is_plugin_dll(&rel) {
            continue;
        }
        if let Ok(meta) = fs::metadata(&file) {
            let mut perm = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            let _ = fs::set_permissions(&file, perm);
        }
        fs::remove_file(&file).map_err(|e| format!("Couldn't delete {}: {e}", file.display()))?;
        removed += 1;
    }
    remove_empty_dirs(dir);
    Ok(removed)
}

fn game_running() -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq RainWorld.exe", "/NH"])
            .creation_flags(0x0800_0000)
            .output();
        if let Ok(out) = out {
            return String::from_utf8_lossy(&out.stdout).to_lowercase().contains("rainworld.exe");
        }
    }
    false
}

enum Msg {
    Branches(usize, Vec<String>),
    Status(String),
    Progress(f32),
    Done(String),
    Fail(String),
}

struct Job {
    url: String,
    dest: PathBuf,
    size: u64,
}

fn download(job: &Job, done: &AtomicU64, total: u64, say: &(dyn Fn(Msg) + Sync)) -> Res<()> {
    if let Some(parent) = job.dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = PathBuf::from(format!("{}.part", job.dest.display()));
    let mut src = get(&job.url, "A file disappeared from GitHub mid-update. Click Update again.")?.into_reader();
    let mut dst = fs::File::create(&tmp).map_err(|e| format!("Couldn't write {}: {e}", tmp.display()))?;
    let mut buf = [0u8; 65536];
    loop {
        let n = src.read(&mut buf).map_err(|e| format!("Download interrupted: {e}"))?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        let so_far = done.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
        say(Msg::Progress(so_far as f32 / total as f32));
    }
    drop(dst);
    let _ = fs::remove_file(&job.dest);
    fs::rename(&tmp, &job.dest).map_err(|e| format!("Couldn't write {}: {e}", job.dest.display()))
}

fn run_update(root: &Path, picks: &[String; 4], say: &(dyn Fn(Msg) + Sync)) -> Res<String> {
    let mut summary = Vec::new();
    let mut jobs = Vec::new();

    for (i, m) in MODS.iter().enumerate() {
        let branch = &picks[i * 2];
        say(Msg::Status(format!("Checking {} assets...", m.label)));
        let sha = branches(m.asset_repo)?
            .remove(branch)
            .ok_or(format!("Branch '{branch}' no longer exists in {}.", m.asset_repo))?;
        let entries = tree(m, &sha)?;
        let dir = root.join(m.name);
        let removed = delete_extras(&dir, &entries)?;
        let mut changed = 0;
        for e in entries.iter().filter(|e| !up_to_date(&dir, e)) {
            let path: Vec<String> = e.rel.split('/').map(url_encode).collect();
            jobs.push(Job {
                url: format!("https://raw.githubusercontent.com/{ORG}/{}/{sha}/{}/{}", m.asset_repo, m.name, path.join("/")),
                dest: dir.join(&e.rel),
                size: e.size,
            });
            changed += 1;
        }
        summary.push(if changed + removed == 0 {
            format!("{} assets: up to date", m.label)
        } else {
            format!("{} assets: {changed} updated, {removed} removed", m.label)
        });
    }

    let total = jobs.iter().map(|j| j.size).sum::<u64>().max(1);
    let (next, done, failed) = (AtomicUsize::new(0), AtomicU64::new(0), Mutex::new(None::<String>));
    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(jobs.len()) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= jobs.len() || failed.lock().unwrap().is_some() {
                    break;
                }
                say(Msg::Status(format!("Downloading assets: {} of {}", i + 1, jobs.len())));
                if let Err(e) = download(&jobs[i], &done, total, say) {
                    failed.lock().unwrap().get_or_insert(e);
                    break;
                }
            });
        }
    });
    if let Some(e) = failed.into_inner().unwrap() {
        return Err(e);
    }

    for (i, m) in MODS.iter().enumerate() {
        say(Msg::Status(format!("Downloading {} code...", m.label)));
        let (name, data) = get_dll(m, &picks[i * 2 + 1])?;
        let plugins = root.join(m.name).join("newest").join("plugins");
        let dest = plugins.join(&name);
        let same = fs::read(&dest).map(|old| old == data).unwrap_or(false);
        fs::create_dir_all(&plugins).map_err(|e| e.to_string())?;
        if let Ok(read) = fs::read_dir(&plugins) {
            for old in read.flatten().map(|d| d.path()) {
                let is_dll = old.extension().map(|x| x.eq_ignore_ascii_case("dll")).unwrap_or(false);
                if is_dll && !(same && old == dest) {
                    fs::remove_file(&old).map_err(|e| format!("Couldn't replace {}: {e}", old.display()))?;
                }
            }
        }
        if !same {
            fs::write(&dest, &data).map_err(|e| format!("Couldn't write {}: {e}", dest.display()))?;
        }
        summary.push(format!("{} code: {}", m.label, if same { "up to date" } else { "new build" }));
    }
    Ok(summary.join("   |   "))
}

#[derive(PartialEq)]
enum Mood {
    Info,
    Good,
    Bad,
}

struct App {
    folder: String,
    picks: [String; 4],
    lists: [Vec<String>; 4],
    filter: [String; 4],
    loaded: usize,
    busy: bool,
    progress: f32,
    status: String,
    mood: Mood,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
}

fn settings_file() -> PathBuf {
    PathBuf::from(std::env::var("APPDATA").unwrap_or_else(|_| ".".into())).join("REUpdater.txt")
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        let saved = fs::read_to_string(settings_file()).unwrap_or_default();
        let mut lines = saved.lines().map(str::to_string);
        let folder = lines.next().unwrap_or_default();
        let picks = std::array::from_fn(|_| lines.next().filter(|s| !s.is_empty()).unwrap_or_else(|| "main".into()));
        let (tx, rx) = channel();
        let app = App {
            folder,
            picks,
            lists: Default::default(),
            filter: Default::default(),
            loaded: 0,
            busy: false,
            progress: 0.0,
            status: "Loading branches...".into(),
            mood: Mood::Info,
            tx,
            rx,
        };
        let (tx, ctx) = (app.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            for (i, (_, repo)) in BOXES.iter().enumerate() {
                let msg = match branches(repo) {
                    Ok(map) => {
                        let mut names: Vec<String> = map.into_keys().collect();
                        names.sort_by_key(|n| (n != "main", n.to_lowercase()));
                        Msg::Branches(i, names)
                    }
                    Err(e) => Msg::Fail(format!("Couldn't load branches: {e}")),
                };
                let _ = tx.send(msg);
                ctx.request_repaint();
            }
        });
        app
    }

    fn save_settings(&self) {
        let _ = fs::write(settings_file(), format!("{}\n{}\n", self.folder, self.picks.join("\n")));
    }

    fn fail(&mut self, text: impl Into<String>) {
        self.status = text.into();
        self.mood = Mood::Bad;
    }

    fn start(&mut self, ctx: &egui::Context) {
        let root = PathBuf::from(self.folder.trim().trim_end_matches(['\\', '/']));
        if self.folder.trim().is_empty() || !root.is_dir() {
            return self.fail("Pick your Rain World mods folder first.");
        }
        let named_mods = root.file_name().map(|n| n.eq_ignore_ascii_case("mods")).unwrap_or(false);
        if !named_mods {
            let answer = rfd::MessageDialog::new()
                .set_title("RE Updater")
                .set_level(rfd::MessageLevel::Warning)
                .set_description(format!(
                    "That folder isn't called \"mods\". The mod folders will be created inside:\n\n{}\n\nContinue?",
                    root.display()
                ))
                .set_buttons(rfd::MessageButtons::YesNo)
                .show();
            if answer != rfd::MessageDialogResult::Yes {
                return;
            }
        }
        if game_running() {
            return self.fail("Close Rain World first, then click Update.");
        }
        self.save_settings();
        self.busy = true;
        self.progress = 0.0;
        self.mood = Mood::Info;
        let (tx, ctx, picks) = (self.tx.clone(), ctx.clone(), self.picks.clone());
        std::thread::spawn(move || {
            let say = |m: Msg| {
                let _ = tx.send(m);
                ctx.request_repaint();
            };
            match run_update(&root, &picks, &say) {
                Ok(summary) => say(Msg::Done(summary)),
                Err(e) => say(Msg::Fail(e)),
            }
        });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Branches(i, names) => {
                    if !names.contains(&self.picks[i]) {
                        self.picks[i] = "main".into();
                    }
                    self.lists[i] = names;
                    self.loaded += 1;
                    if self.loaded == 4 && self.mood != Mood::Bad {
                        self.status = "Ready.".into();
                    }
                }
                Msg::Status(s) => self.status = s,
                Msg::Progress(p) => self.progress = p,
                Msg::Done(summary) => {
                    self.busy = false;
                    self.progress = 1.0;
                    self.mood = Mood::Good;
                    self.status = format!("Done.   {summary}");
                }
                Msg::Fail(e) => {
                    self.busy = false;
                    self.fail(e);
                }
            }
        }

        let idle = !self.busy;
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.label("Rain World mods folder");
            ui.horizontal(|ui| {
                ui.add_enabled(idle, egui::TextEdit::singleline(&mut self.folder).desired_width(350.0));
                if ui.add_enabled(idle, egui::Button::new("Browse")).clicked() {
                    if let Some(dir) = rfd::FileDialog::new().set_title("Select Rain World's mods folder").pick_folder() {
                        self.folder = dir.display().to_string();
                    }
                }
            });
            ui.add_space(4.0);

            egui::Grid::new("branches").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                for i in 0..4 {
                    ui.label(BOXES[i].0);
                    ui.add_enabled_ui(idle, |ui| {
                        egui::ComboBox::from_id_salt(i)
                            .selected_text(self.picks[i].as_str())
                            .width(340.0)
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                            .show_ui(ui, |ui| {
                                ui.add(egui::TextEdit::singleline(&mut self.filter[i]).hint_text("Type to filter"));
                                let filter = self.filter[i].to_lowercase();
                                for name in self.lists[i].iter().filter(|n| n.to_lowercase().contains(&filter)) {
                                    if ui.selectable_label(self.picks[i] == *name, name).clicked() {
                                        self.picks[i] = name.clone();
                                        self.filter[i].clear();
                                        ui.memory_mut(|m| m.close_popup());
                                    }
                                }
                            });
                    });
                    ui.end_row();
                }
            });
            ui.add_space(4.0);

            ui.vertical_centered(|ui| {
                let button = egui::Button::new("Update").min_size(egui::vec2(120.0, 30.0));
                if ui.add_enabled(idle && self.loaded == 4, button).clicked() {
                    self.start(ctx);
                }
            });
            ui.add(egui::ProgressBar::new(self.progress).desired_height(14.0));
            let color = match self.mood {
                Mood::Info => ui.visuals().text_color(),
                Mood::Good => egui::Color32::from_rgb(40, 150, 60),
                Mood::Bad => egui::Color32::from_rgb(200, 50, 50),
            };
            ui.colored_label(color, self.status.as_str());
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_settings();
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([470.0, 330.0]).with_resizable(false),
        ..Default::default()
    };
    eframe::run_native("RE Updater", options, Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx)))))
}
