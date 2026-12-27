//! 全工程共用的数据模型。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{owner, sys, version::Version};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    Node,
    Python,
    Java,
    Go,
}

impl Runtime {
    pub const ALL: [Runtime; 4] = [Runtime::Node, Runtime::Python, Runtime::Java, Runtime::Go];

    pub fn id(self) -> &'static str {
        match self {
            Runtime::Node => "node",
            Runtime::Python => "python",
            Runtime::Java => "java",
            Runtime::Go => "go",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Runtime::Node => "Node.js",
            Runtime::Python => "Python",
            Runtime::Java => "Java",
            Runtime::Go => "Go",
        }
    }

    /// 代表这个运行时的主命令。
    pub fn command(self) -> &'static str {
        #[cfg(unix)]
        {
            match self {
                Runtime::Python => "python3",
                other => other.id(),
            }
        }
        #[cfg(windows)]
        {
            self.id()
        }
    }

    /// 主命令对应的可执行文件名（Windows 带 `.exe`）。
    pub fn exe_name(self) -> &'static str {
        #[cfg(unix)]
        {
            self.command()
        }
        #[cfg(windows)]
        {
            match self {
                Runtime::Node => "node.exe",
                Runtime::Python => "python.exe",
                Runtime::Java => "java.exe",
                Runtime::Go => "go.exe",
            }
        }
    }

    /// Windows 上对应的无窗口图形子系统程序名（`pythonw.exe`、`javaw.exe`）。
    #[allow(dead_code)]
    pub fn windowless_exe(self) -> Option<&'static str> {
        #[cfg(unix)]
        {
            let _ = self;
            None
        }
        #[cfg(windows)]
        {
            match self {
                Runtime::Python => Some("pythonw.exe"),
                Runtime::Java => Some("javaw.exe"),
                _ => None,
            }
        }
    }

    /// 是否为无控制台黑窗口的伴随命令（`pythonw`、`javaw`）。
    #[cfg(windows)]
    pub fn is_windowless_tool(cmd: &str) -> bool {
        let stem = cmd.strip_suffix(".exe").or_else(|| cmd.strip_suffix(".EXE")).unwrap_or(cmd);
        stem.eq_ignore_ascii_case("pythonw") || stem.eq_ignore_ascii_case("javaw")
    }

    /// 安装根目录 `root` 下可能存放主可执行文件的相对布局（按优先级排列）。
    ///
    /// Windows 上 `node.exe`、`python.exe` 直接位于安装根目录，Java 与 Go 位于 `bin`。
    #[allow(dead_code)]
    pub fn exe_candidates(self, root: &Path) -> Vec<PathBuf> {
        #[cfg(unix)]
        {
            vec![root.join("bin").join(self.command())]
        }
        #[cfg(windows)]
        {
            match self {
                Runtime::Node => vec![root.join("node.exe"), root.join("bin").join("node.exe")],
                Runtime::Python => vec![root.join("python.exe"), root.join("bin").join("python.exe")],
                Runtime::Java => vec![root.join("bin").join("java.exe")],
                Runtime::Go => vec![root.join("bin").join("go.exe")],
            }
        }
    }

    /// 由发现的主可执行文件路径反推安装根目录 `root`。
    pub fn root_from_exe(self, exe: &Path) -> Option<PathBuf> {
        #[cfg(unix)]
        {
            let _ = self;
            Some(exe.parent()?.parent()?.to_owned())
        }
        #[cfg(windows)]
        {
            let dir = exe.parent()?;
            let sub = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if sub.eq_ignore_ascii_case("bin") || sub.eq_ignore_ascii_case("scripts") {
                dir.parent().map(Path::to_owned)
            } else if matches!(self, Runtime::Node | Runtime::Python) {
                Some(dir.to_owned())
            } else {
                None
            }
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.to_ascii_lowercase().as_str() {
            "node" | "nodejs" | "node.js" => Runtime::Node,
            "python" | "python3" | "py" => Runtime::Python,
            "java" | "jdk" | "openjdk" => Runtime::Java,
            "go" | "golang" => Runtime::Go,
            _ => return None,
        })
    }
}

/// 谁装的，决定了我们能对它做什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OwnerKind {
    /// 由 codamend 下载
    Managed,
    /// 系统包管理器
    System,
    /// nvm、pyenv、conda 等版本管理器
    Manager,
    /// 手工解压、没有登记过的独立目录
    Standalone,
    /// 位于某个项目内部，项目一删就没了
    Project,
    /// 随 IDE 或应用附带
    Bundled,
    /// 临时目录、下载目录、缓存
    Temp,
    /// 本机其他用户的。root 能看到它们，但登记后等于以 root 身份运行别人随时能改的程序
    Other,
    /// 应用商店占位程序（如 `WindowsApps` 下的 `python.exe`），运行会弹出商店窗口，绝不执行与登记
    Stub,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Owner {
    pub kind: OwnerKind,
    pub name: String,
    /// 由它的主人来卸载时该用的命令。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub remove: Option<String>,
}

impl Owner {
    /// 位置是否稳定到可以登记为长期来源。
    pub fn adoptable(&self) -> bool {
        matches!(self.kind, OwnerKind::Managed | OwnerKind::System | OwnerKind::Manager | OwnerKind::Standalone)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Health {
    Ok {
        /// 能用但有缺口，例如 Python 没编进 ssl。
        #[serde(skip_serializing_if = "Vec::is_empty", default)]
        notes: Vec<String>,
    },
    /// 位置不可信，只做静态识别，没有运行过。
    Unverified,
    Broken {
        reason: String,
    },
}

impl Health {
    pub fn usable(&self) -> bool {
        matches!(self, Health::Ok { .. })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Install {
    pub runtime: Runtime,
    pub version: Version,
    /// 真实可执行文件（已解开符号链接），同时是唯一标识。
    pub exe: PathBuf,
    pub root: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub arch: Option<String>,
    /// 发行方或特殊形态：Temurin、JRE、conda……
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub flavor: Option<String>,
    pub owner: Owner,
    pub health: Health,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub size: Option<u64>,
    /// 识别时可执行文件的修改时间，用来发现它后来被原地升级过。
    #[serde(default)]
    pub mtime: i64,
}

impl Install {
    pub fn bin(&self) -> &Path {
        self.exe.parent().unwrap_or(&self.root)
    }

    /// Python 在 Windows 上存放 `pip.exe` 与第三方命令行工具的 `Scripts` 目录。
    #[allow(dead_code)]
    pub fn scripts_dir(&self) -> Option<PathBuf> {
        #[cfg(windows)]
        if self.runtime == Runtime::Python {
            return Some(self.root.join("Scripts"));
        }
        None
    }

    /// 这份安装对外提供命令的目录列表（Windows 的 Python 同时包含根目录与 `Scripts`）。
    #[allow(dead_code)]
    pub fn bin_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = vec![self.bin().to_owned()];
        if let Some(scripts) = self.scripts_dir().filter(|d| !dirs.contains(d)) {
            dirs.push(scripts);
        }
        dirs
    }

    /// Node 自带 `npm-cli.js` 的位置（Windows 垫片直接用 `node.exe` 执行它，避免经过 `.cmd` 批处理）。
    #[allow(dead_code)]
    pub fn npm_cli_js(&self) -> Option<PathBuf> {
        if self.runtime != Runtime::Node {
            return None;
        }
        ["node_modules/npm/bin/npm-cli.js", "lib/node_modules/npm/bin/npm-cli.js"]
            .into_iter()
            .map(|rel| self.root.join(rel))
            .find(|p| p.is_file())
    }

    /// 这份安装里某条命令的位置。
    ///
    /// Fedora、openSUSE 把几个版本装在同一个目录里，用 `node-22`、`npm-22` 这样的后缀区分；
    /// Windows 上 `node.exe`、`python.exe` 直接在根目录，`pip.exe` 在 `Scripts`，Java/Go 在 `bin`。
    pub fn tool(&self, cmd: &str) -> PathBuf {
        #[cfg(unix)]
        {
            if cmd == self.runtime.id() {
                return self.exe.clone();
            }
            let name = self.exe.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            let suffix = name.strip_prefix(self.runtime.id()).unwrap_or_default();
            let named = self.bin().join(format!("{cmd}{suffix}"));
            if !suffix.is_empty() && named.exists() { named } else { self.bin().join(cmd) }
        }
        #[cfg(windows)]
        {
            let stem = [".exe", ".cmd", ".bat", ".EXE", ".CMD", ".BAT"]
                .into_iter()
                .find_map(|ext| cmd.strip_suffix(ext))
                .unwrap_or(cmd);
            if stem.eq_ignore_ascii_case(self.runtime.id())
                || (self.runtime == Runtime::Python && stem.eq_ignore_ascii_case("python3"))
            {
                return self.exe.clone();
            }
            if Runtime::is_windowless_tool(stem) {
                return self.bin().join(format!("{}.exe", stem.to_ascii_lowercase()));
            }
            match self.runtime {
                Runtime::Python => {
                    let scripts = self.root.join("Scripts");
                    for dir in [&scripts, self.bin()] {
                        for ext in ["exe", "cmd", "bat"] {
                            let candidate = dir.join(format!("{stem}.{ext}"));
                            if candidate.exists() {
                                return candidate;
                            }
                        }
                    }
                    scripts.join(format!("{stem}.exe"))
                }
                Runtime::Node => {
                    for ext in ["cmd", "exe", "bat"] {
                        let candidate = self.bin().join(format!("{stem}.{ext}"));
                        if candidate.exists() {
                            return candidate;
                        }
                    }
                    self.bin().join(format!("{stem}.cmd"))
                }
                Runtime::Java | Runtime::Go => self.bin().join(format!("{stem}.exe")),
            }
        }
    }

    /// 目录是否只属于这个运行时。`/usr`、`~`、`C:\Windows` 这类公共位置不能整体搬动或统计体积。
    ///
    /// 有人会把单个程序放进 `~/bin`，那样推出来的目录就是整个家目录，所以还要看有没有运行时自己的文件。
    pub fn exclusive(&self) -> bool {
        #[cfg(unix)]
        {
            const SHARED: [&str; 5] = ["/usr", "/usr/local", "/opt/homebrew", "/home/linuxbrew/.linuxbrew", "/opt"];
            let mark = match self.runtime {
                Runtime::Node => "include/node".to_owned(),
                Runtime::Python => format!("lib/python{}", self.version.line_text(Runtime::Python)),
                Runtime::Java => "release".to_owned(),
                Runtime::Go => "VERSION".to_owned(),
            };
            !SHARED.iter().any(|s| self.root == Path::new(s))
                && !self.root.ends_with(".local")
                && !sys::home_dir().is_some_and(|home| home.starts_with(&self.root))
                && self.root.join(mark).exists()
        }
        #[cfg(windows)]
        {
            let has_mark = match self.runtime {
                Runtime::Node => {
                    self.root.join("node_modules/npm").exists()
                        || self.root.join("nodevars.bat").exists()
                        || self.root.join("include/node").exists()
                }
                Runtime::Python => self.root.join("Lib").exists() || self.root.join("DLLs").exists(),
                Runtime::Java => self.root.join("release").exists(),
                Runtime::Go => self.root.join("VERSION").exists(),
            };
            !is_windows_shared_dir(&self.root) && has_mark
        }
    }

    /// 同一条卸载命令也对得上的另一份安装，例如备份里的旧家目录。
    ///
    /// 这些命令只认版本号，照着运行删掉的可能是另一份。
    pub fn has_twin(&self, all: &[Install]) -> bool {
        let apart = |o: &Install| !o.root.starts_with(&self.root) && !self.root.starts_with(&o.root);
        self.owner.remove.is_some() && all.iter().any(|o| o.owner.remove == self.owner.remove && apart(o))
    }

    /// 让它的主人卸载它的命令，在哪都能照抄。可能删错的不给，见 `has_twin`。
    pub fn uninstaller(&self, all: &[Install]) -> Option<String> {
        let home = sys::real_path(&sys::home_dir()?);
        owner::uninstaller(self, &home).filter(|_| !self.has_twin(all))
    }

    /// 用来看出原地换过没有的时间。pnpm 放在全局的 `node` 是它自己的垫片，实际用哪个版本写在旁边。
    pub fn stamp(exe: &Path) -> Option<i64> {
        let own = sys::mtime(exe)?;
        let target = format!(".pnpm-shim-v1-{}-target", exe.file_name()?.to_str()?);
        Some(sys::mtime(&exe.with_file_name(target)).unwrap_or(own))
    }

    /// 登记的信息是否还对得上：文件没有消失，也没有被包管理器原地换掉。
    pub fn fresh(&self) -> bool {
        Self::stamp(&self.exe) == Some(self.mtime)
    }

    /// 可以登记并由垫片调用。
    pub fn eligible(&self) -> bool {
        self.owner.adoptable() && self.health.usable() && !(self.runtime == Runtime::Python && self.version.major() < 3)
    }

    /// 体检时发现的缺口，代号见 `scan::note_text`。
    pub fn lacks(&self, code: &str) -> bool {
        matches!(&self.health, Health::Ok { notes } if notes.iter().any(|n| n == code))
    }

    pub fn spec(&self) -> String {
        format!("{}@{}", self.runtime.id(), self.version)
    }

    /// 测试用：按当前平台的可执行文件布局放一个空文件，当作一份能用的安装。
    #[cfg(test)]
    pub fn sample(rt: Runtime, version: &str, root: &std::path::Path) -> Self {
        #[cfg(windows)]
        assert!(
            crate::sys::real_path(root).starts_with(crate::sys::real_path(&std::env::temp_dir())),
            "运行时测试样本必须位于临时目录：{}",
            root.display()
        );
        let exe = rt.exe_candidates(root).remove(0);
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "").unwrap();
        Install {
            runtime: rt,
            version: Version::parse(rt, version).unwrap(),
            root: root.to_owned(),
            arch: None,
            flavor: None,
            owner: Owner { kind: OwnerKind::Manager, name: "nvm".into(), remove: None },
            health: Health::Ok { notes: Vec::new() },
            size: None,
            mtime: sys::mtime(&exe).unwrap(),
            exe,
        }
    }
}

#[cfg(windows)]
fn is_windows_shared_dir(dir: &Path) -> bool {
    if dir.parent().is_none() {
        return true;
    }
    let norm_of = |p: &Path| p.display().to_string().replace('\\', "/").trim_end_matches('/').to_ascii_lowercase();
    let norm = norm_of(dir);
    let bytes = norm.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rel = norm[2..].trim_start_matches('/');
        const SHARED_REL: &[&str] = &[
            "",
            "windows",
            "windows/system32",
            "windows/syswow64",
            "program files",
            "program files (x86)",
            "program files/common files",
            "program files (x86)/common files",
            "program files/microsoft",
            "program files (x86)/microsoft",
            "programdata",
            "users",
        ];
        if SHARED_REL.contains(&rel) {
            return true;
        }
    }
    if let Some(home) = sys::home_dir().map(|h| sys::real_path(&h)) {
        let real_dir = sys::real_path(dir);
        let home_norm = norm_of(&home);
        let dir_norm = norm_of(&real_dir);
        // 家目录自身及其所有祖先目录（如 `C:\Users`）都不是单份运行时的专属目录。
        if home_norm == dir_norm || home_norm.starts_with(&format!("{dir_norm}/")) {
            return true;
        }
        const HOME_SHARED: &[&str] = &[
            "appdata",
            "appdata/local",
            "appdata/roaming",
            "appdata/local/programs",
            "appdata/local/microsoft",
            "appdata/local/microsoft/windowsapps",
        ];
        if let Some(rest) = dir_norm.strip_prefix(&format!("{home_norm}/"))
            && HOME_SHARED.contains(&rest)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    #[test]
    fn versions_sharing_one_directory_are_told_apart_by_suffix() {
        let bin = sys::temp_dir("suffix");
        ["node", "node-20", "node-22", "npm", "npm-20"].iter().for_each(|n| fs::write(bin.join(n), "").unwrap());
        let at = |name: &str| Install {
            runtime: Runtime::Node,
            version: Version { nums: vec![20], pre: None },
            exe: bin.join(name),
            root: "/usr".into(),
            arch: None,
            flavor: None,
            owner: Owner { kind: OwnerKind::System, name: String::new(), remove: None },
            health: Health::Unverified,
            size: None,
            mtime: 0,
        };
        assert_eq!(at("node-20").tool("node"), bin.join("node-20"));
        assert_eq!(at("node-20").tool("npm"), bin.join("npm-20"));
        assert_eq!(at("node-22").tool("npm"), bin.join("npm"), "没有带后缀的就用通用的那个");
        assert_eq!(at("node").tool("npm"), bin.join("npm"));
        fs::remove_dir_all(bin).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_runtime_layout_places_exes_and_companion_tools_correctly() {
        let dir = sys::temp_dir("win-layout");
        let node = Install::sample(Runtime::Node, "22.11.0", &dir.join("nodejs"));
        assert_eq!(node.exe, dir.join("nodejs").join("node.exe"));
        assert_eq!(Runtime::Node.root_from_exe(&node.exe), Some(dir.join("nodejs")));
        assert_eq!(node.tool("npm"), dir.join("nodejs").join("npm.cmd"));

        let py = Install::sample(Runtime::Python, "3.12.6", &dir.join("Python312"));
        assert_eq!(py.exe, dir.join("Python312").join("python.exe"));
        assert_eq!(Runtime::Python.root_from_exe(&py.exe), Some(dir.join("Python312")));
        assert_eq!(py.tool("pythonw"), dir.join("Python312").join("pythonw.exe"));
        assert_eq!(py.tool("pip"), dir.join("Python312").join("Scripts").join("pip.exe"));

        let java = Install::sample(Runtime::Java, "21.0.5", &dir.join("jdk-21"));
        assert_eq!(java.exe, dir.join("jdk-21").join("bin").join("java.exe"));
        assert_eq!(Runtime::Java.root_from_exe(&java.exe), Some(dir.join("jdk-21")));
        assert_eq!(java.tool("javaw"), dir.join("jdk-21").join("bin").join("javaw.exe"));
        assert_eq!(java.tool("javac"), dir.join("jdk-21").join("bin").join("javac.exe"));

        let go = Install::sample(Runtime::Go, "1.23.4", &dir.join("Go"));
        assert_eq!(go.exe, dir.join("Go").join("bin").join("go.exe"));
        assert_eq!(Runtime::Go.root_from_exe(&go.exe), Some(dir.join("Go")));
        assert_eq!(go.tool("gofmt"), dir.join("Go").join("bin").join("gofmt.exe"));
        assert!(!Owner { kind: OwnerKind::Stub, name: "Microsoft Store".into(), remove: None }.adoptable());

        // 跨盘符公共目录、厂商共享父目录（如 `C:\Program Files\Microsoft`）及用户家目录祖先绝不能判为独占目录
        for shared in [
            r"C:\",
            r"D:\",
            r"C:\Windows",
            r"D:\Program Files",
            r"C:\Program Files\Microsoft",
            r"C:\Program Files (x86)\Microsoft",
            r"C:\ProgramData",
            r"C:\Users",
        ] {
            assert!(is_windows_shared_dir(Path::new(shared)), "{shared}");
            let fake = Install {
                root: PathBuf::from(shared),
                exe: PathBuf::from(shared).join("bin").join("java.exe"),
                ..java.clone()
            };
            assert!(!fake.exclusive(), "{shared}");
        }
        if let Some(home) = sys::home_dir() {
            assert!(is_windows_shared_dir(&home));
            assert!(is_windows_shared_dir(&home.join("AppData/Local/Programs")));
        }
        fs::create_dir_all(dir.join("jdk-21")).unwrap();
        fs::write(dir.join("jdk-21").join("release"), "JAVA_VERSION=\"21.0.5\"\n").unwrap();
        assert!(java.exclusive());

        fs::remove_dir_all(dir).unwrap();
    }
}
