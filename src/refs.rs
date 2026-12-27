//! 还有谁写死了某份安装的路径。
//!
//! PATH、项目声明和虚拟环境之外，别处的链接、脚本首行、定时任务、系统服务、编辑器和 AI 代理的配置里
//! 也会直接写着路径。建议卸载之前都要看一遍：它们坏了，用户往往过很久才发现。

#[cfg(unix)]
use std::io::Read;
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

use crate::{model::Install, owner, probe::ShellKind, rc, state::Ctx, sys, walk};

/// 家目录里要看的目录和往下看几层：shell 和编辑器的配置、自启动、用户服务、AI 代理、JetBrains 登记的 SDK。
const HOME: &[(&str, u16)] = &[
    ("", 0),
    (".config", 3),
    (".bashrc.d", 1),
    (".profile.d", 1),
    (".zshrc.d", 1),
    (".zsh", 1),
    (".oh-my-zsh/custom", 2),
    (".vim", 2),
    (".emacs.d", 1),
    (".doom.d", 1),
    (".ipython", 2),
    (".jupyter", 1),
    (".local/share/jupyter/kernels", 2),
    (".local/share/applications", 1),
    (".local/share/systemd/user", 1),
    (".claude", 0),
    (".claude/hooks", 1),
    (".codex", 0),
    (".gemini", 0),
    (".cursor", 0),
    (".codeium/windsurf", 0),
    (".vscode-server/data/Machine", 0),
    (".cursor-server/data/Machine", 0),
    (".m2", 0),
    (".gradle", 0),
    (".gradle/init.d", 1),
    (".pm2", 0),
    (".cargo", 0),
];
#[cfg(unix)]
const SYSTEM: &[(&str, u16)] = &[
    ("/etc/crontab", 0),
    ("/var/spool/cron", 2),
    ("/etc/cron.d", 1),
    ("/etc/cron.hourly", 1),
    ("/etc/cron.daily", 1),
    ("/etc/cron.weekly", 1),
    ("/etc/cron.monthly", 1),
    ("/etc/systemd/system", 2),
    ("/etc/systemd/user", 2),
    ("/usr/local/lib/systemd/system", 1),
    ("/usr/lib/systemd/system", 1),
    ("/etc/init.d", 1),
    ("/etc/rc.local", 0),
    ("/etc/environment", 0),
    ("/etc/profile.d", 1),
    ("/etc/supervisor/conf.d", 1),
    ("/etc/supervisord.d", 1),
];
const IN_PROJECT: &[(&str, u16)] = &[
    ("", 0),
    ("scripts", 1),
    ("bin", 1),
    (".vscode", 0),
    (".cursor", 0),
    (".claude", 0),
    (".idea", 1),
    (".husky", 1),
    (".devcontainer", 0),
];
/// 浏览器、聊天软件的数据，缓存，和装进来的插件。里面没有用户自己写的配置，却有成千上万个文件。
const SKIP_DIRS: &[&str] = &[
    "google-chrome",
    "google-chrome-beta",
    "chromium",
    "BraveSoftware",
    "microsoft-edge",
    "vivaldi",
    "opera",
    "Slack",
    "discord",
    "Signal",
    "logs",
    "History",
    "workspaceStorage",
    "globalStorage",
    "blob_storage",
    "IndexedDB",
    "Local Storage",
    "Session Storage",
    "Service Worker",
    "Crashpad",
    "node_modules",
    ".git",
    "elpa",
    "straight",
    "plugged",
    "bundle",
    "undo",
    "swap",
    "backup",
];
/// 家目录在各种文件里的写法：shell、VS Code 和 Cursor、JetBrains、systemd。
const HOME_NAMES: &[&str] = &["${HOME}", "$HOME", "${env:HOME}", "${userHome}", "$USER_HOME$", "%h"];
/// 更大的多半是数据。配置文件都不大，`~/.claude.json` 这类边用边长的可能有几兆。
const LIMIT: u64 = 16 << 20;
const PROJECT_LIMIT: u64 = 256 << 10;

/// (写着它的文件或链接, 指向的真实位置)
pub struct Refs(Vec<(PathBuf, PathBuf)>, #[cfg(windows)] pub bool);

impl Refs {
    /// `links` 是全盘扫描时见到的、指向某份安装的链接；`bins` 是用户自己放命令的目录。
    pub fn gather(ctx: &Ctx, links: &[PathBuf], projects: &[PathBuf], bins: &[PathBuf]) -> Self {
        #[cfg(unix)]
        let mut found: Vec<(PathBuf, PathBuf)> =
            links.iter().filter_map(|l| Some((l.clone(), fs::canonicalize(l).ok()?))).collect();
        #[cfg(windows)]
        let mut found: Vec<(PathBuf, PathBuf)> = {
            let fixed = fixed_drive_letters();
            links
                .iter()
                .filter(|l| is_on_fixed_drive(l, &fixed))
                .filter_map(|l| fs::metadata(l).ok().map(|_| (l.clone(), sys::real_path(l))))
                .collect()
        };
        let mut look = |who: &Path, text: &str| {
            found.extend(paths(text, &ctx.home).into_iter().map(|real| (who.to_owned(), real)));
        };
        let home = files_in(HOME.iter().map(|(d, depth)| (ctx.home.join(d), *depth)));
        // 家目录下只看点文件，其余的是用户的文档和数据。
        let hidden = |f: &PathBuf| f.file_name().is_some_and(|n| n.as_encoded_bytes().starts_with(b"."));
        let mut files: Vec<PathBuf> = home.into_iter().filter(|f| f.parent() != Some(&ctx.home) || hidden(f)).collect();
        let vars = [("HOME".to_owned(), ctx.home.display().to_string())].into();
        // 很多人把配置拆到别的文件里，再由启动脚本加载。
        for shell in [ShellKind::Bash, ShellKind::Zsh, ShellKind::Fish] {
            for rc in rc::paths(shell, &ctx.home, &vars) {
                files.extend(rc::sourced(&read(&rc, LIMIT, false), &vars));
            }
        }
        files.push(ctx.home.join(".ssh/config"));
        #[cfg(unix)]
        files.extend(files_in(SYSTEM.iter().map(|(d, depth)| (d.into(), *depth))));
        #[cfg(windows)]
        let mut incomplete = windows_refs(ctx, &mut look).is_err();
        #[cfg(windows)]
        files.extend(windows_files(ctx, &mut incomplete));
        // 同一个服务在 /etc/systemd/system 里往往有好几个链接，只看一次，报出最直接的那个。
        files.sort_by_key(|f| f.components().count());
        let mut seen = BTreeSet::new();
        for file in files.into_iter().filter(|f| !is_noise(f)) {
            if seen.insert(sys::real_path(&file)) {
                let text = read(&file, LIMIT, false);
                #[cfg(windows)]
                if text.is_empty() && critical(&file) && unreadable(&file) {
                    incomplete = true;
                }
                look(&file, &text);
            }
        }
        let inner = projects.iter().flat_map(|dir| IN_PROJECT.iter().map(|(d, depth)| (dir.join(d), *depth)));
        #[cfg(unix)]
        let inner = files_in(inner);
        #[cfg(windows)]
        let inner = windows_directories(inner, &mut incomplete);
        for file in inner.into_iter().filter(|f| !is_noise(f) && f.parent() != Some(&ctx.home)) {
            let limit = PROJECT_LIMIT;
            #[cfg(windows)]
            let limit = if critical(&file) { LIMIT } else { limit };
            let text = read(&file, limit, false);
            #[cfg(windows)]
            if text.is_empty() && critical(&file) && unreadable(&file) {
                incomplete = true;
            }
            look(&file, &text);
        }
        // 用户自己的命令只看脚本，编译好的程序不用读。/usr/local 里的脚本多半是管理员写的，一样要看。
        #[cfg(unix)]
        let system: [PathBuf; 2] = ["/usr/local/bin", "/usr/local/sbin"].map(PathBuf::from);
        #[cfg(windows)]
        let system: [PathBuf; 0] = [];
        let dirs: BTreeSet<&PathBuf> = bins.iter().chain(&system).collect();
        for file in dirs.into_iter().flat_map(|dir| fs::read_dir(dir).into_iter().flatten().flatten()) {
            look(&file.path(), &read(&file.path(), LIMIT, true));
        }
        #[cfg(unix)]
        if let Ok(out) = sys::capture(sys::tool("crontab").arg("-l")) {
            look(Path::new("crontab"), &out.stdout);
        }
        Refs(
            found,
            #[cfg(windows)]
            incomplete,
        )
    }

    /// 虚拟环境没有独立的 Install。外部引用即便只指向 Scripts 里的一个工具，也不能把环境清掉。
    #[cfg(windows)]
    pub fn directory_user(&self, dir: &Path, origin: &Path) -> Option<&Path> {
        use crate::win::vars::normalize_win_path;
        let key = |p: &Path| normalize_win_path(&p.to_string_lossy());
        let root = key(dir);
        let inside = |p: &Path| Path::new(&key(p)).starts_with(&root);
        self.0
            .iter()
            .find_map(|(who, to)| (inside(to) && !inside(who) && key(who) != key(origin)).then_some(who.as_path()))
    }

    /// 谁指着这份安装。它自己和它的管理器内部的不算，卸载时会一起处理。
    pub fn to(&self, ctx: &Ctx, install: &Install) -> BTreeSet<&Path> {
        let home = owner::territory(&install.root, &ctx.layout.root);
        let bin = ctx.home.join(".local/bin");
        let inner = |who: &Path| {
            // 管理器内部只有“当前版本”“默认版本”这两种链接表示有人在用。
            let picked = ["current", "default"].iter().any(|n| who.ends_with(n));
            // uv 装 Python 时会在这里放 python3.12 这样的链接，卸载时自己删掉。
            let name = who.file_name().and_then(OsStr::to_str).unwrap_or_default();
            let by_uv = install.owner.name == "uv" && who.parent() == Some(&bin) && name.starts_with("python");
            let own = home.as_ref().is_some_and(|h| who.starts_with(h));
            // fnm 给每个终端各建一个通往它的链接，从那里看进去的还是它自己。
            let place = who.parent().map(sys::real_path).unwrap_or_default();
            place.starts_with(&install.root) || by_uv || (own && !picked)
        };
        self.0
            .iter()
            .filter(|(who, real)| part_of(install, real) && !inner(who))
            .map(|(who, _)| who.as_path())
            .collect()
    }
}

/// `real` 是不是这份安装里的。系统目录里还有别的程序，只有它自己算。
pub fn part_of(install: &Install, real: &Path) -> bool {
    if install.exclusive() { real.starts_with(&install.root) } else { real == install.exe }
}

/// 展开其中的目录，单个的文件原样返回。链接也要：管理员常把写好的服务链接到 /etc 里。
fn files_in(places: impl Iterator<Item = (PathBuf, u16)>) -> Vec<PathBuf> {
    let (dirs, files): (Vec<_>, Vec<_>) = places.partition(|(p, _)| p.is_dir());
    let (mut found, _) = checked_files(dirs);
    found.extend(files.into_iter().map(|(p, _)| p));
    found
}

fn checked_files(dirs: Vec<(PathBuf, u16)>) -> (Vec<PathBuf>, bool) {
    let out = Mutex::new(Vec::new());
    let visit = |dir: &Path, entries: &[walk::Entry]| {
        let files = entries.iter().filter(|e| e.kind != walk::Kind::Dir).map(|e| dir.join(&e.name));
        out.lock().unwrap_or_else(|e| e.into_inner()).extend(files);
        walk::Next::All
    };
    let skip = |_: &Path, name: &OsStr| {
        SKIP_DIRS.iter().any(|s| name == *s)
            || name.to_str().is_some_and(|n| n.contains("Cache") || n.contains("cache"))
    };
    let stats = walk::walk(dirs, visit, skip);
    (out.into_inner().unwrap_or_else(|e| e.into_inner()), stats.denied > 0)
}

/// 提到了路径也不表示在用的：历史记录、备份、日志、包管理器的锁文件。放密码的不用看。
fn is_noise(file: &Path) -> bool {
    #[cfg(windows)]
    if file.extension().is_some_and(|e| ["lnk", "cmd", "ps1", "bat", "sh"].iter().any(|s| e.eq_ignore_ascii_case(s))) {
        return false;
    }
    let name = file.file_name().and_then(OsStr::to_str).unwrap_or_default();
    let secret = [".netrc", ".pgpass", ".my.cnf", ".git-credentials", ".Xauthority", ".ICEauthority"].contains(&name);
    let part = ["history", "hist", "viminfo", ".zcompdump", ".pre-oh-my-zsh"].iter().any(|p| name.contains(p));
    let tail = [".bak", ".old", ".orig", ".save", ".swp", "~", ".log", ".lock", "-lock.json", "-lock.yaml", ".sum"];
    secret || part || tail.iter().any(|t| name.ends_with(t))
}

/// 读不了、太大或不是文本的，都当作空的。
#[cfg(unix)]
fn read(path: &Path, limit: u64, only_scripts: bool) -> String {
    let load = || {
        let meta = fs::metadata(path).ok().filter(|m| m.is_file() && m.len() <= limit)?;
        let mut file = fs::File::open(path).ok()?;
        let mut head = [0; 2];
        if only_scripts && (meta.len() < 2 || file.read_exact(&mut head).is_err() || head != *b"#!") {
            return None;
        }
        fs::read_to_string(path).ok()
    };
    load().unwrap_or_default()
}

/// Windows 下经 `sys::read_file` 读取（拦截命名管道与字符设备），`only_scripts` 仅看批处理、PowerShell 与 `#!` 脚本。
#[cfg(windows)]
fn read(path: &Path, limit: u64, only_scripts: bool) -> String {
    let load = || {
        use std::os::windows::fs::MetadataExt;
        let meta = fs::symlink_metadata(path).ok()?;
        if !meta.is_file() || meta.len() > limit || meta.file_attributes() & 0x400 != 0 {
            return None;
        }
        let ext = path.extension().and_then(OsStr::to_str).unwrap_or_default();
        if only_scripts && !["cmd", "bat", "ps1", "sh", "lnk"].iter().any(|s| ext.eq_ignore_ascii_case(s)) {
            if meta.len() < 2 || ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("dll") {
                return None;
            }
            let bytes = sys::read_file(path)?;
            return bytes.starts_with(b"#!").then(|| String::from_utf8(bytes).ok())?;
        }
        let bytes = sys::read_file(path)?;
        if bytes.len() as u64 > limit {
            return None;
        }
        if ext.eq_ignore_ascii_case("lnk") {
            return Some(shortcut(&bytes));
        }
        if let Some(wide) =
            bytes.strip_prefix(&[0xff, 0xfe]).or_else(|| bytes.starts_with(b"<\0").then_some(&bytes[..]))
        {
            let wide: Vec<_> = wide.as_chunks::<2>().0.iter().map(|p| u16::from_le_bytes(*p)).collect();
            return String::from_utf16(&wide).ok();
        }
        String::from_utf8(bytes).ok()
    };
    load().unwrap_or_default()
}

/// 只读 Shell Link 的本地路径与参数；不经 Shell 解析快捷方式，避免触发网络或安装器。
#[cfg(windows)]
fn shortcut(bytes: &[u8]) -> String {
    let word = |b: &[u8]| u16::from_le_bytes([b[0], b[1]]);
    let number = |n: usize| Some(u32::from_le_bytes(bytes.get(n..n + 4)?.try_into().ok()?) as usize);
    let mut found = String::new();
    let mut parse = || -> Option<()> {
        if number(0)? != 0x4c {
            return None;
        }
        let flags = number(20)?;
        let mut pos = 0x4c;
        if flags & 1 != 0 {
            // LinkTargetIDList
            pos += 2 + usize::from(word(bytes.get(pos..pos + 2)?));
        }
        if flags & 2 != 0 {
            // LinkInfo
            let end = pos + number(pos)?;
            let info = bytes.get(pos..end)?;
            if number(pos + 8)? & 1 != 0 {
                let utf16 = if number(pos + 4)? >= 0x24 { number(pos + 28)? } else { 0 };
                let text = if utf16 > 0 {
                    let units: Vec<_> = info
                        .get(utf16..)?
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|p| u16::from_le_bytes(*p))
                        .take_while(|u| *u != 0)
                        .collect();
                    String::from_utf16_lossy(&units)
                } else {
                    let local = info.get(number(pos + 16)?..)?.split(|b| *b == 0).next()?;
                    String::from_utf8_lossy(local).into_owned()
                };
                found.push_str(&text);
                found.push('\n');
            }
            pos = end;
        }
        for bit in [4, 8, 16, 32] {
            // 名称、相对路径、起始位置、参数
            if flags & bit == 0 {
                continue;
            }
            let n = usize::from(word(bytes.get(pos..pos + 2)?));
            pos += 2;
            let wide = flags & 0x80 != 0;
            let end = pos + if wide { n * 2 } else { n };
            let data = bytes.get(pos..end)?;
            if wide {
                let units: Vec<_> = data.as_chunks::<2>().0.iter().map(|p| u16::from_le_bytes(*p)).collect();
                found.push_str(&String::from_utf16_lossy(&units));
            } else {
                found.push_str(&String::from_utf8_lossy(data));
            }
            found.push('\n');
            pos = end;
        }
        Some(())
    };
    let _ = parse();
    found
}

#[cfg(windows)]
fn unreadable(file: &Path) -> bool {
    match fs::symlink_metadata(file) {
        Ok(m) => m.is_file() && m.len() > 0,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

#[cfg(windows)]
fn critical(file: &Path) -> bool {
    file.ancestors().any(|p| p.ends_with("System32/Tasks"))
        || file.extension().and_then(OsStr::to_str).is_some_and(|ext| {
            ["ps1", "bat", "cmd", "json", "toml", "yaml", "yml", "ini", "xml"]
                .iter()
                .any(|e| ext.eq_ignore_ascii_case(e))
        })
}

#[cfg(windows)]
fn windows_files(ctx: &Ctx, incomplete: &mut bool) -> Vec<PathBuf> {
    let real = sys::is_real_profile_home(&ctx.home);
    let roaming = real
        .then(|| sys::env("APPDATA"))
        .flatten()
        .map(PathBuf::from)
        .filter(|p| sys::is_local_drive_path(p))
        .unwrap_or_else(|| ctx.home.join("AppData/Roaming"));
    let mut dirs = vec![
        (ctx.home.join("Desktop"), 0),
        (ctx.home.join("Documents/WindowsPowerShell"), 0),
        (ctx.home.join("Documents/PowerShell"), 0),
        (roaming.join("Microsoft/Windows/Start Menu/Programs"), 6),
        (roaming.join("JetBrains"), 2),
        (roaming.join("jupyter/kernels"), 1),
    ];
    for app in ["Code", "Code - Insiders", "Cursor", "Windsurf", "VSCodium", "Qoder", "Antigravity"] {
        dirs.push((roaming.join(app).join("User"), 1));
    }
    if real {
        if let Some(dir) = Path::new(sys::tool("cmd.exe").get_program()).parent() {
            dirs.push((dir.join("Tasks"), 8));
        }
        if let Some(base) = sys::env("ProgramData").map(PathBuf::from).filter(|p| sys::is_local_drive_path(p)) {
            dirs.push((base.join("Microsoft/Windows/Start Menu/Programs"), 6));
        }
    }
    let desktop = ctx.home.join("Desktop");
    windows_directories(dirs, incomplete)
        .into_iter()
        .filter(|p| {
            p.parent() != Some(&desktop)
                || p.extension().is_some_and(|e| ["lnk", "cmd", "bat", "ps1"].iter().any(|s| e.eq_ignore_ascii_case(s)))
        })
        .collect()
}

#[cfg(windows)]
fn windows_directories(dirs: impl IntoIterator<Item = (PathBuf, u16)>, incomplete: &mut bool) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for (dir, depth) in dirs {
        match fs::metadata(&dir) {
            Ok(m) if m.is_dir() => roots.push((dir, depth)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Ok(_) => (),
            Err(_) => *incomplete = true,
        }
    }
    let (files, skipped) = checked_files(roots);
    *incomplete |= skipped;
    files
}

#[cfg(windows)]
fn windows_refs(ctx: &Ctx, look: &mut impl FnMut(&Path, &str)) -> std::io::Result<()> {
    use crate::win::registry::{
        self,
        RegHive::{Hkcu, Hklm},
        RegRoot,
    };
    let root = RegRoot::from_env()?;
    if !root.is_redirected() && !sys::is_real_profile_home(&ctx.home) {
        return Ok(());
    }
    for (hive, path, values) in [
        (Hklm, r"SYSTEM\CurrentControlSet\Services", &["ImagePath"][..]),
        (Hklm, r"Software\Microsoft\Windows\CurrentVersion\App Paths", &["", "Path"]),
        (Hklm, r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\App Paths", &["", "Path"]),
        (Hkcu, r"Software\Microsoft\Windows\CurrentVersion\App Paths", &["", "Path"]),
    ] {
        for name in registry::list_subkeys(&root, hive, path)? {
            let key = format!(r"{path}\{name}");
            let who = PathBuf::from(format!(r"{}\{key}", hive.short_name()));
            for value in values {
                if let Some(v) = registry::read_value(&root, hive, &key, value)? {
                    look(&who, &v.text);
                }
            }
        }
    }
    for hive in [Hkcu, Hklm] {
        if let Some(v) = registry::read_value(&root, hive, registry::CMD_AUTORUN_SUBKEY, "AutoRun")? {
            look(Path::new("cmd AutoRun"), &v.text);
        }
    }
    Ok(())
}

#[cfg(windows)]
fn fixed_drive_letters() -> Vec<u8> {
    sys::local_fixed_drives()
        .into_iter()
        .filter_map(|d| d.as_os_str().to_str()?.as_bytes().first().copied())
        .filter(u8::is_ascii_alphabetic)
        .map(|b| b.to_ascii_lowercase())
        .collect()
}

#[cfg(windows)]
fn is_on_fixed_drive(path: &Path, fixed: &[u8]) -> bool {
    let Some(s) = path.to_str() else { return false };
    let b = s.as_bytes();
    b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && matches!(b[2], b'/' | b'\\')
        && fixed.contains(&b[0].to_ascii_lowercase())
}

/// 文本里写着的、确实存在的绝对路径，已经解开链接。注释里的不算。
///
/// 家目录的各种写法都认得，见 `HOME_NAMES`。
#[cfg(unix)]
fn paths(text: &str, home: &Path) -> BTreeSet<PathBuf> {
    // 家目录名里可能有空格，切分之前先换成一个记号。
    const MARK: &str = "\u{1}";
    let mut full = String::new();
    for line in text.lines().filter(|l| l.starts_with("#!") || !l.trim_start().starts_with(['#', ';'])) {
        full += line.trim_start_matches("#!");
        full.push('\n');
    }
    let home = home.display().to_string();
    for name in [home.as_str(), &home.replace(' ', "\\ ")].iter().chain(HOME_NAMES) {
        full = full.replace(name, MARK);
    }
    // fish 把变量存成文件时，用这个写法隔开列表里的各项。
    let full = full.replace("\\x1e", " ");
    let words: BTreeSet<&str> = full.split(|c: char| c.is_whitespace() || "\"'`:=,;()[]{}<>|&".contains(c)).collect();
    let absolute = words.into_iter().filter_map(|word| {
        let word = word.trim_end_matches('\\').replace(MARK, &home);
        let word = word.strip_prefix("~/").map_or(word.clone(), |rest| format!("{home}/{rest}"));
        (word.starts_with('/') && word.len() > 1).then(|| PathBuf::from(word))
    });
    absolute.filter_map(|p| fs::canonicalize(p).ok()).collect()
}

/// Windows 下仅识别本地固定磁盘盘符开头的绝对路径，绝不将 `https://...` 拆出的 `//域名/...`、UNC 共享或命名管道交给文件系统打开。
#[cfg(windows)]
fn paths(text: &str, home: &Path) -> BTreeSet<PathBuf> {
    let fixed = fixed_drive_letters();
    if fixed.is_empty() {
        return BTreeSet::new();
    }
    let home_str = home.display().to_string();
    let home_json = home_str.replace('\\', r"\\");
    let mut candidates = BTreeSet::new();

    for raw_line in text.lines() {
        let trimmed = raw_line.trim_start();
        if !raw_line.starts_with("#!")
            && (trimmed.starts_with(['#', ';']) || trimmed.to_ascii_lowercase().starts_with("rem "))
        {
            continue;
        }
        let mut line = raw_line.trim_start_matches("#!").to_owned();
        if line.contains(['%', '$']) {
            for marker in ["%USERPROFILE%", "$env:USERPROFILE", "${env:USERPROFILE}"]
                .into_iter()
                .chain(HOME_NAMES.iter().copied())
            {
                let lower = line.to_ascii_lowercase();
                let marker = marker.to_ascii_lowercase();
                if !lower.contains(&marker) {
                    continue;
                }
                let mut next = String::new();
                let mut start = 0;
                for (at, _) in lower.match_indices(&marker) {
                    next.push_str(&line[start..at]);
                    next.push_str(&home_str);
                    start = at + marker.len();
                }
                next.push_str(&line[start..]);
                line = next;
            }
        }
        if line.contains(&home_json) && home_json != home_str {
            line = line.replace(&home_json, &home_str);
        }
        if line.contains(r"\\") {
            line = line.replace(r"\\", r"\");
        }
        // PowerShell 单引号字面量用两个单引号表示路径中的撇号。
        for piece in line.split_once('\'').and_then(|(_, right)| right.rsplit_once('\'')).map(|p| p.0).into_iter() {
            collect_win_drive_candidates(&piece.replace("''", "'"), &home_str, &fixed, &mut candidates);
        }
        // 提取引号包裹段（支持 `C:\Program Files\...` 带空格路径）与普通空白/分隔符切分段（不按 `:` 切分，保留盘符 `C:\`）。
        for piece in line.split(['"', '<', '>']).chain(line.split('\'')) {
            collect_win_drive_candidates(piece, &home_str, &fixed, &mut candidates);
            for token in piece.split(|c: char| c.is_whitespace() || "`=,;()[]{}<>|&".contains(c)) {
                collect_win_drive_candidates(token, &home_str, &fixed, &mut candidates);
            }
        }
    }

    candidates
        .into_iter()
        .filter(|p| {
            is_on_fixed_drive(p, &fixed) && (fs::metadata(p).is_ok() || p.starts_with(home.join(".virtualenvs")))
        })
        .map(|p| sys::real_path(&p))
        .collect()
}

#[cfg(windows)]
fn collect_win_drive_candidates(raw: &str, home_str: &str, fixed: &[u8], out: &mut BTreeSet<PathBuf>) {
    let s = raw.trim().trim_end_matches(['\\', '/']);
    if s.is_empty() {
        return;
    }
    let expanded = if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix(r"~\")) {
        format!(r"{home_str}\{rest}")
    } else {
        s.to_owned()
    };
    let b = expanded.as_bytes();
    if b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && matches!(b[2], b'/' | b'\\')
        && fixed.contains(&b[0].to_ascii_lowercase())
    {
        out.insert(PathBuf::from(expanded));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn finds_paths_however_the_home_directory_is_written() {
        for name in ["refs", "refs 我的 家"] {
            let home = fs::canonicalize(sys::temp_dir(name)).unwrap();
            for name in ["a", "b", "c", "d", "e", "f", "g", "h", "off"] {
                fs::create_dir_all(home.join(name).join("bin")).unwrap();
                fs::write(home.join(name).join("bin/node"), "").unwrap();
            }
            std::os::unix::fs::symlink(home.join("f"), home.join("link")).unwrap();
            let text = format!(
                "#!{0}/a/bin/node --flag\nExecStart=%h/b/bin/node srv.js\nexport PATH=\"$HOME/c/bin:${{HOME}}/d/bin:$PATH\"\n\
                {{\"command\": \"~/e/bin/node\", \"x\": \"${{userHome}}/g/bin/node\"}}\n# {0}/off/bin/node\n; {0}/off/bin/node\n\
                x={0}/gone/bin y={1}/link/bin/node\nSETUVAR fish_user_paths:/x\\x1e{0}/h/bin\\x1e/y",
                home.display(),
                home.display().to_string().replace(' ', "\\ "),
            );
            let found: Vec<PathBuf> = paths(&text, &home).into_iter().collect();
            let want =
                ["a/bin/node", "b/bin/node", "c/bin", "d/bin", "e/bin/node", "f/bin/node", "g/bin/node", "h/bin"];
            assert_eq!(found, want.map(|p| home.join(p)));
            fs::remove_dir_all(home).unwrap();
        }
    }

    #[test]
    fn looks_where_people_keep_their_settings() {
        let home = fs::canonicalize(sys::temp_dir("settings")).unwrap();
        let node = Install::sample(crate::model::Runtime::Node, "20.1.0", &home.join("opt/node"));
        let exe = node.exe.display().to_string();
        let seen = [
            ".vimrc",
            ".bash_aliases",
            ".bashrc.d/node.sh",
            ".config/nvim/lua/plugins/lsp.lua",
            ".config/systemd/user/a.service",
            ".local/share/jupyter/kernels/js/kernel.json",
            "dotfiles/node.sh",
            "work/app/scripts/deploy.sh",
            "work/app/Makefile",
        ];
        let unseen = [
            ".bash_history",
            ".bashrc.bak",
            ".config/google-chrome/Default/Preferences",
            ".config/x/Code Cache/x",
            "notes.txt",
            "work/app/package-lock.json",
        ];
        for file in seen.iter().chain(&unseen) {
            fs::create_dir_all(home.join(file).parent().unwrap()).unwrap();
            fs::write(home.join(file), format!("run {exe} x\n")).unwrap();
        }
        fs::write(home.join(".bashrc"), ". ~/dotfiles/node.sh\n").unwrap();
        let ctx = Ctx::at(&home);
        let refs = Refs::gather(&ctx, &[], &[home.join("work/app")], &[]);
        let found: BTreeSet<PathBuf> =
            refs.0.iter().filter(|(_, to)| *to == node.exe).map(|(who, _)| who.clone()).collect();
        assert_eq!(found, seen.iter().map(|f| home.join(f)).collect());
        fs::remove_dir_all(home).unwrap();
    }
}

#[cfg(all(test, windows))]
mod win_tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn windows_paths_finds_local_drive_refs_and_never_dials_unc_or_urls() {
        let home = sys::real_path(&sys::temp_dir("win-refs"));
        let py = home.join("Program Files").join("Python 3.12").join("python.exe");
        let node = home.join("tools").join("node.exe");
        fs::create_dir_all(py.parent().unwrap()).unwrap();
        fs::create_dir_all(node.parent().unwrap()).unwrap();
        fs::write(&py, "pe").unwrap();
        fs::write(&node, "pe").unwrap();

        let py_json = py.display().to_string().replace('\\', r"\\");
        let text = format!(
            "{{\n\
               \"$schema\": \"https://json.schemastore.org/tsconfig\",\n\
               \"registry\": \"https://registry.npmjs.org/\",\n\
               \"unc\": \"\\\\\\\\192.0.2.1\\\\share\\\\node.exe\",\n\
               \"pipe\": \"\\\\\\\\.\\\\pipe\\\\codamend_never_open\",\n\
               \"python.defaultInterpreterPath\": \"{py_json}\",\n\
               \"script\": \"%USERPROFILE%\\\\tools\\\\node.exe\"\n\
             }}\n\
             REM {0}\\tools\\gone.exe\n",
            home.display()
        );
        let t0 = Instant::now();
        let found = paths(&text, &home);
        assert!(t0.elapsed().as_secs() < 2, "解析引用耗时异常：{:?}", t0.elapsed());
        assert!(found.contains(&sys::real_path(&py)), "{found:?}");
        assert!(found.contains(&sys::real_path(&node)), "{found:?}");
        assert_eq!(found.len(), 2, "{found:?}");
        for var in ["%UserProfile%", "$Env:UserProfile", "${env:userProfile}"] {
            let quoted = format!(r#""{var}\.virtualenvs\lost\Scripts\python.exe""#);
            assert!(paths(&quoted, &home).contains(&home.join(r".virtualenvs\lost\Scripts\python.exe")));
        }
        fs::remove_dir_all(home).unwrap();
    }
}
