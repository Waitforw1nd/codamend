//! 判断一份工具链是谁装的。
//!
//! 归属决定处置方式：别人装的东西只登记、不搬动，要删也交给原来的工具删。

use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{
    git,
    model::{Install, Owner, OwnerKind, Runtime},
    sys, ui,
    version::Version,
};

/// Windows 上同一种安装包或运行时的分发渠道（供第一步注册表扫描归属接入）。
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowsPackageSource {
    /// 用户直接运行官方 `.msi` 或 `.exe` 安装包。
    OfficialInstaller,
    /// `winget install`（通过 ARP `WinGetPackageIdentifier` 或本地 `installed.db` `productcodes` 精确关联）。
    Winget { id: String, product_code: Option<String> },
    /// `scoop install`（用户目录 `scoop\apps\<app>\<ver>` 或全局 `SCOOP_GLOBAL`）。
    Scoop { app: String, global: bool },
    /// `choco install`（实际载荷包及可选的同版本空元包，如 `["python3", "python312"]`；严禁加 `-x`）。
    Chocolatey { packages: Vec<String> },
    /// 新版官方 Python 安装管理器（`%LocalAppData%\Python\pythoncore-*`，ARP 含 `ManagedByPyManager == 1`）。
    PythonManager { tag: String, uninstall_command: Option<String> },
    /// Microsoft Store 真实安装的应用包（`Program Files\WindowsApps\PythonSoftwareFoundation...`）。
    MicrosoftStore { package_full_name: String },
}

/// Windows 注册表（三处 `Uninstall`、PEP 514 `Software\Python` 等）中查到的安装记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallerEntry {
    /// 规范化后的安装根目录。
    pub install_location: PathBuf,
    pub display_name: String,
    pub display_version: Option<String>,
    pub publisher: Option<String>,
    /// 注册表子项名（如 MSI ProductCode `{GUID}` 或包名）。
    pub key_name: String,
    /// 注册表登记的 `QuietUninstallString` 或 `UninstallString`。
    pub uninstall_string: Option<String>,
    /// 是否为原生 MSI 安装包（`WindowsInstaller == 1`）。
    pub is_msi: bool,
    /// 是否来自机器级 `HKLM`（卸载需管理员权限；`HKCU` 用户级无需提权）。
    pub is_machine_wide: bool,
    /// 若核实由 winget / Chocolatey / Python 安装管理器代管，优先生出对应管理器的卸载命令。
    pub managed_by: Option<WindowsPackageSource>,
}

impl InstallerEntry {
    /// 生成无需交互、可原样照抄的静默卸载命令；拿不准的不硬凑。
    pub fn uninstaller_command(&self) -> Option<String> {
        match &self.managed_by {
            Some(WindowsPackageSource::Winget { id, product_code }) => {
                if let Some(code) = product_code.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(format!(
                        "winget uninstall --product-code \"{code}\" --exact --silent --disable-interactivity --accept-source-agreements"
                    ))
                } else if !id.trim().is_empty() {
                    Some(format!(
                        "winget uninstall --id \"{}\" --exact --silent --disable-interactivity --accept-source-agreements",
                        id.trim()
                    ))
                } else {
                    None
                }
            }
            Some(WindowsPackageSource::Scoop { app, global }) if !app.is_empty() => {
                Some(if *global { format!("scoop uninstall --global {app}") } else { format!("scoop uninstall {app}") })
            }
            Some(WindowsPackageSource::Chocolatey { packages }) => {
                let list: Vec<&str> =
                    packages.iter().map(String::as_str).map(str::trim).filter(|s| !s.is_empty()).collect();
                (!list.is_empty()).then(|| format!("choco uninstall {} -y", list.join(" ")))
            }
            Some(WindowsPackageSource::PythonManager { tag, uninstall_command }) => uninstall_command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| (!tag.trim().is_empty()).then(|| format!("py uninstall --yes {}", tag.trim()))),
            Some(WindowsPackageSource::MicrosoftStore { .. }) => None,
            _ => {
                // 原生 MSI 的 UninstallString 常为 `MsiExec.exe /I{GUID}`（会弹图形向导），统一转为无交互静默卸载。
                if self.is_msi && self.key_name.starts_with('{') && self.key_name.ends_with('}') {
                    Some(format!("msiexec.exe /x \"{}\" /qn /norestart", self.key_name))
                } else {
                    self.uninstall_string.as_ref().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
                }
            }
        }
    }

    pub fn owner_kind_and_name(&self) -> (OwnerKind, &'static str) {
        match &self.managed_by {
            Some(WindowsPackageSource::Winget { .. }) => (OwnerKind::Manager, "winget"),
            Some(WindowsPackageSource::Scoop { .. }) => (OwnerKind::Manager, "Scoop"),
            Some(WindowsPackageSource::Chocolatey { .. }) => (OwnerKind::Manager, "Chocolatey"),
            Some(WindowsPackageSource::PythonManager { .. }) => (OwnerKind::Manager, "Python 安装管理器"),
            Some(WindowsPackageSource::MicrosoftStore { .. }) => (OwnerKind::System, "Microsoft Store"),
            None | Some(WindowsPackageSource::OfficialInstaller) => (OwnerKind::System, "官方安装包"),
        }
    }
}

/// 判断路径是否为 `%LocalAppData%\Microsoft\WindowsApps` 下未安装的商店占位程序（`!PythonRedirector`）。
///
/// 注意：`Microsoft\WindowsApps` 下所有 MSIX 执行别名（包括真实 `winget.exe`、`wt.exe` 与已安装的商店 Python）
/// 在磁盘上都是 0 字节 `IO_REPARSE_TAG_APPEXECLINK (0x8000001B)` 文件，绝不能单凭“0 字节”把 `winget.exe` 判为占位程序。
/// TODO(step1): 接入 `sys::app_exec_link_target(path)`，仅当 `AppUserModelId` 以 `!PythonRedirector` 结尾
/// （或目标指向 `AppInstallerPythonRedirector.exe`）时判为未安装占位程序，已安装的商店真 Python 则读取目标 PE 登记。
pub fn is_store_stub(path: &Path) -> bool {
    let norm = path.display().to_string().replace('\\', "/").to_ascii_lowercase();
    if !norm.contains("/microsoft/windowsapps/") {
        return false;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_ascii_lowercase();
    matches!(name.as_str(), "python.exe" | "python3.exe") && norm.ends_with(&format!("/microsoft/windowsapps/{name}"))
}

/// Windows 上常见版本管理器的路径特征：(归一化路径特征, 管理器名称, 卸载命令模板)。
const WIN_MANAGERS: &[(&str, &str, &str)] = &[
    ("/pyenv-win/versions/", "pyenv-win", "pyenv uninstall -f {dir}"),
    ("/scoop/apps/", "Scoop", "scoop uninstall {dir}"),
    ("/chocolatey/lib/", "Chocolatey", "choco uninstall {dir} -y"),
    (
        "/microsoft/winget/packages/",
        "winget",
        "winget uninstall --id \"{winget_id}\" --exact --silent --disable-interactivity --accept-source-agreements",
    ),
    ("/python/pythoncore-", "Python 安装管理器", "py uninstall --yes {py_tag}"),
    ("/volta/tools/image/node/", "Volta", ""),
];

/// Windows 环境变量可指定的管理器根目录：(名称, 变量名, 相对家目录默认位置)。
#[cfg(windows)]
const WIN_HOMES: &[(&str, &str, &str)] = &[
    ("nvm-windows", "NVM_HOME", "AppData/Roaming/nvm"),
    ("pyenv-win", "PYENV", ".pyenv/pyenv-win"),
    ("pyenv-win", "PYENV_HOME", ".pyenv/pyenv-win"),
    ("scoop", "SCOOP", "scoop"),
    ("choco", "ChocolateyInstall", ""),
    ("conda", "CONDA", ""),
];

/// Windows 上各管理器惯用的根目录，相对用户目录 `%UserProfile%`。
#[cfg(windows)]
const WIN_USUAL: &[&str] = &[
    "AppData/Roaming/nvm",
    "AppData/Local/nvm",
    "AppData/Roaming/fnm",
    "AppData/Local/fnm",
    "AppData/Local/fnm_multishells",
    "AppData/Local/Volta",
    "AppData/Local/pnpm",
    "AppData/Local/mise",
    "AppData/Roaming/uv",
    "AppData/Local/uv",
    "AppData/Local/Python",
    "AppData/Local/Microsoft/WinGet",
    ".pyenv/pyenv-win",
    "scoop",
    ".jabba",
    "Miniconda3",
    "Anaconda3",
    "miniforge3",
    "mambaforge",
];

/// (路径特征, 名称, 卸载命令模板)。`{v}` 替换为版本，`{dir}` 替换为安装目录名。
const MANAGERS: &[(&str, &str, &str)] = &[
    ("/.nvm/versions/node/", "nvm", "nvm uninstall {v}"),
    ("/nvm/versions/node/", "nvm", "nvm uninstall {v}"),
    ("/fnm/node-versions/", "fnm", "fnm uninstall {v}"),
    ("/.fnm/node-versions/", "fnm", "fnm uninstall {v}"),
    ("/.volta/tools/image/node/", "volta", ""),
    ("/pnpm/nodejs/", "pnpm env", "pnpm env remove --global {v}"),
    ("/.nodenv/versions/", "nodenv", "nodenv uninstall -f {dir}"),
    ("/n/versions/node/", "n", "n rm {v}"),
    ("/.asdf/installs/nodejs/", "asdf", "asdf uninstall nodejs {dir}"),
    ("/.asdf/installs/python/", "asdf", "asdf uninstall python {dir}"),
    ("/.asdf/installs/java/", "asdf", "asdf uninstall java {dir}"),
    ("/.asdf/installs/golang/", "asdf", "asdf uninstall golang {dir}"),
    ("/mise/installs/node/", "mise", "mise uninstall node@{dir}"),
    ("/mise/installs/python/", "mise", "mise uninstall python@{dir}"),
    ("/mise/installs/java/", "mise", "mise uninstall java@{dir}"),
    ("/mise/installs/go/", "mise", "mise uninstall go@{dir}"),
    ("/.proto/tools/node/", "proto", "proto uninstall node {dir} --yes"),
    ("/.proto/tools/python/", "proto", "proto uninstall python {dir} --yes"),
    ("/.proto/tools/go/", "proto", "proto uninstall go {dir} --yes"),
    ("/.pyenv/versions/", "pyenv", "pyenv uninstall -f {dir}"),
    ("/uv/python/", "uv", "uv python uninstall {v}"),
    ("/.sdkman/candidates/java/", "SDKMAN", "sdk uninstall java {dir}"),
    ("/.jabba/jdk/", "jabba", "jabba uninstall {dir}"),
    ("/.gvm/gos/", "gvm", "gvm uninstall {dir}"),
    ("/.goenv/versions/", "goenv", "goenv uninstall -f {dir}"),
    ("/pkg/mod/golang.org/toolchain@", "Go 自动下载", ""),
    ("/sdk/go1", "golang.org/dl", "rm -rf ~/sdk/go1{dir}"),
    ("/.jdks/", "IntelliJ IDEA", ""),
    ("/.gradle/jdks/", "Gradle", ""),
    ("/Cellar/", "Homebrew", ""),
    ("/nix/store/", "Nix", ""),
];

/// 根目录改了名、放在别处时（`NVM_DIR=/opt/node`、开发容器的 /usr/local/sdkman），按里面的样子认：
/// (放各个版本的目录, 证明是它的文件, 上表里的路径特征)。
const RENAMED: &[(&str, &str, &str)] = &[
    ("/versions/node/", "nvm.sh", "/.nvm/versions/node/"),
    ("/node-versions/", "aliases", "/fnm/node-versions/"),
    ("/tools/image/node/", "tools/inventory", "/.volta/tools/image/node/"),
    ("/versions/", "libexec/nodenv", "/.nodenv/versions/"),
    ("/versions/", "libexec/pyenv", "/.pyenv/versions/"),
    ("/versions/", "libexec/goenv", "/.goenv/versions/"),
    ("/candidates/java/", "bin/sdkman-init.sh", "/.sdkman/candidates/java/"),
    ("/gos/", "scripts/gvm", "/.gvm/gos/"),
    ("/installs/nodejs/", "plugins/nodejs", "/.asdf/installs/nodejs/"),
    ("/installs/python/", "plugins/python", "/.asdf/installs/python/"),
    ("/installs/java/", "plugins/java", "/.asdf/installs/java/"),
    ("/installs/golang/", "plugins/golang", "/.asdf/installs/golang/"),
    ("/tools/node/", "tools/proto", "/.proto/tools/node/"),
    ("/tools/python/", "tools/proto", "/.proto/tools/python/"),
    ("/tools/go/", "tools/proto", "/.proto/tools/go/"),
];

/// 各个管理器放东西的根目录：(名字, 环境变量, 默认位置)。
const HOMES: &[(&str, &str, &str)] = &[
    ("nvm", "NVM_DIR", ".nvm"),
    ("fnm", "FNM_DIR", ".local/share/fnm"),
    ("volta", "VOLTA_HOME", ".volta"),
    ("pnpm", "PNPM_HOME", ".local/share/pnpm"),
    ("nodenv", "NODENV_ROOT", ".nodenv"),
    ("asdf", "ASDF_DATA_DIR", ".asdf"),
    ("mise", "MISE_DATA_DIR", ".local/share/mise"),
    ("proto", "PROTO_HOME", ".proto"),
    ("pyenv", "PYENV_ROOT", ".pyenv"),
    ("sdk", "SDKMAN_DIR", ".sdkman"),
    ("jenv", "JENV_ROOT", ".jenv"),
    ("jabba", "JABBA_HOME", ".jabba"),
    ("goenv", "GOENV_ROOT", ".goenv"),
    ("gvm", "GVM_ROOT", ".gvm"),
];
/// 只是 shell 函数、要先加载才有的管理器，和加载它的脚本。Arch 和 Homebrew 把 nvm.sh 放在别处。
const LOADERS: &[(&str, &[&str])] = &[
    ("nvm", &["nvm.sh", "/usr/share/nvm/nvm.sh", "/home/linuxbrew/.linuxbrew/opt/nvm/nvm.sh"]),
    ("sdk", &["bin/sdkman-init.sh"]),
    ("gvm", &["scripts/gvm"]),
];

/// 各个管理器惯用的根目录，相对家目录。
const USUAL: &[&str] = &[
    ".nvm",
    ".config/nvm",
    ".fnm",
    ".local/share/fnm",
    ".volta",
    ".local/share/pnpm",
    ".nodenv",
    ".jenv",
    "n/n",
    ".asdf",
    ".local/share/mise",
    ".proto",
    ".pyenv",
    ".local/share/uv",
    ".sdkman",
    ".jabba",
    ".gvm",
    ".goenv",
    "go/pkg",
    "sdk",
    ".jdks",
    ".gradle",
    ".linuxbrew/Cellar",
    // Miniforge 的文档里装在 `~/conda`。
    "conda",
    "miniconda",
    "miniconda3",
    "anaconda",
    "anaconda3",
    "miniforge3",
    "mambaforge",
    "micromamba",
    ".local/share/mamba",
];
/// 除了 `HOMES` 里的，还有这些变量会把根目录换到别处：(变量, 往上几层, 要接在后面的一段)。
const MOVED: &[(&str, usize, &str)] = &[
    ("N_PREFIX", 0, "n"),
    ("XDG_CONFIG_HOME", 0, "nvm"),
    ("XDG_DATA_HOME", 0, "fnm"),
    ("XDG_DATA_HOME", 0, "pnpm"),
    ("XDG_DATA_HOME", 0, "mise"),
    ("XDG_DATA_HOME", 0, "uv"),
    ("XDG_DATA_HOME", 0, "mamba"),
    ("UV_PYTHON_INSTALL_DIR", 1, ""),
    ("GOPATH", 0, "pkg"),
    ("GRADLE_USER_HOME", 0, ""),
    ("HOMEBREW_CELLAR", 0, ""),
    ("CONDA_EXE", 2, ""),
    ("CONDA_PREFIX", 0, ""),
    ("MAMBA_ROOT_PREFIX", 0, ""),
];
/// 管理器放各个版本的目录，相对它的根目录。
const SHELVES: &[&str] = &[
    // nvm、n
    "versions/node",
    // pyenv、nodenv、goenv、jenv
    "versions",
    // fnm
    "node-versions",
    // volta
    "tools/image/node",
    // pnpm
    "nodejs",
    // mise、asdf
    "installs/node",
    "installs/nodejs",
    "installs/python",
    "installs/java",
    "installs/go",
    "installs/golang",
    // proto
    "tools/node",
    "tools/python",
    "tools/go",
    // uv
    "python",
    // SDKMAN、jabba、Gradle
    "candidates/java",
    "jdk",
    "jdks",
    // gvm、Go 自动下载的
    "gos",
    "mod/golang.org",
];
/// 管理员装软件的地方。`/usr` 里别的目录归发行版，见 `packaged`。
#[cfg(unix)]
const SYSTEM: &[&str] = &["/usr/local", "/opt", "/nix", "/home/linuxbrew/.linuxbrew"];

/// 环境变量从哪里读。
pub type Env<'a> = &'a dyn Fn(&str) -> Option<PathBuf>;

/// 用户用环境变量指定的管理器根目录。
pub fn designated(env: Env) -> Vec<PathBuf> {
    #[cfg(windows)]
    let extra = WIN_HOMES.iter();
    #[cfg(unix)]
    let extra = [].iter();
    let homes = HOMES.iter().chain(extra).map(|(_, var, _)| (*var, 0, ""));
    let dirs = homes.chain(MOVED.iter().copied()).filter_map(|(var, up, rest)| {
        let dir = env(var).filter(|dir| dir.is_absolute())?;
        Some(sys::real_path(&dir.ancestors().nth(up)?.join(rest)))
    });
    dirs.collect()
}

/// 本机的管理器真正放东西的地方：惯用的位置、`more` 里用户指定的、登记过的，还有 conda 自己记着的各个环境。
///
/// 只凭路径长得像不算数。克隆来的仓库、解压的压缩包里也可以有 `nvm/versions/node/v20/bin/node`，
/// 当成是 nvm 装的，就会去运行它，还会建议用户加载它旁边的 nvm.sh。
pub fn grounds(home: &Path, known: &[Install], more: &[PathBuf]) -> Vec<PathBuf> {
    #[cfg(windows)]
    let extra = WIN_USUAL.iter();
    #[cfg(unix)]
    let extra = [].iter();
    let usual = USUAL.iter().chain(extra).filter_map(|dir| {
        let real = sys::real_path(&home.join(dir));
        // 不带点的名字太普通，克隆来的仓库也会叫 `sdk`；Windows 的 AppData 是系统应用数据目录。
        (dir.starts_with('.') || dir.starts_with("AppData/") || project(&real, home).is_none()).then_some(real)
    });
    // 0.1 只看路径像不像，仓库里的也登记过。
    let known = known.iter().filter(|i| i.owner.kind == OwnerKind::Manager && !stray(&i.root, home));
    let known = known.map(|i| keeper(&i.root).map_or_else(|| i.root.clone(), |k| k.ground));
    let envs = conda_envs(home);
    let bases: Vec<PathBuf> = envs.iter().filter_map(|env| maker(env)).collect();
    let mut out = Vec::new();
    for dir in usual.chain(known).chain(more.iter().cloned()).chain(envs).chain(bases) {
        if !out.contains(&dir) {
            out.push(dir);
        }
    }
    out
}

/// 建了这个环境的 conda 装在哪里。没有做过 `conda init` 的，只有这里看得出来。
///
/// 环境的历史里写着当时运行的是哪个 conda。不能从 `~/conda/envs/ml` 这样的位置去猜：在克隆来的仓库里
/// 照惯例 `conda create -p ./envs/dev`，整个仓库就会被当成一套 conda，里面的程序都会被运行。
fn maker(env: &Path) -> Option<PathBuf> {
    let text = sys::read_text(&env.join("conda-meta/history"))?;
    let last = text.lines().rev().find_map(|line| line.strip_prefix("# cmd: "))?;
    let makers = [
        "/bin/conda ",
        "/bin/conda-env ",
        "/bin/mamba ",
        "/condabin/conda ",
        r"\Scripts\conda-script.py ",
        r"\Scripts\conda.exe ",
        r"\Scripts\conda ",
        r"\Library\bin\mamba.exe ",
        r"\_conda.exe ",
        r"\condabin\conda.bat ",
    ];
    let at = makers.iter().filter_map(|name| last.find(name)).min()?;
    sys::noted_path(&last[..at]).filter(|base| is_conda(base))
}

fn is_conda(root: &Path) -> bool {
    root.join("conda-meta").is_dir()
}

/// 用户放进 PATH 的命令是哪个管理器的，那个管理器就是他在用的，别的版本也一样可信。
/// 装在家目录里的 Homebrew、只把一个版本放进 PATH 的 nvm 都是这样。
pub fn behind(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let programs = dirs.iter().flat_map(|dir| Runtime::ALL.map(|rt| (rt, dir.join(rt.exe_name()))));
    let roots = programs.filter_map(|(rt, exe)| rt.root_from_exe(&sys::real_path(&exe)));
    let managers = roots.filter_map(|root| keeper(&root).filter(|k| k.fits(&root)).map(|k| k.ground));
    let cellars = dirs.iter().filter_map(|dir| fs::canonicalize(dir.parent()?.join("Cellar")).ok());
    managers.chain(cellars).collect()
}

/// 管理器里列着的各个版本的 `bin`，不管实际放在哪里。
///
/// 家目录小的机器上，人们会把放版本的目录整个挪到大盘上，原位留个链接；`mise link`、
/// `sdk install java 名字 目录`、`jenv add` 登记进去的，在管理器那里也只是一个链接。
pub fn listed(grounds: &[PathBuf]) -> Vec<PathBuf> {
    // conda 的各个环境里只有它自己；建在仓库里的，旁边就是仓库带来的东西。
    let grounds = grounds.iter().filter(|dir| !is_conda(dir));
    let shelves = grounds.flat_map(|dir| SHELVES.iter().map(move |shelf| dir.join(shelf)));
    let entries = shelves.flat_map(|dir| fs::read_dir(dir).into_iter().flatten().flatten()).map(|e| e.path());
    // pyenv 的插件把虚拟环境也放在这里。
    let entries = entries.filter(|dir| !dir.join("pyvenv.cfg").exists());
    entries.flat_map(|dir| ["bin", "installation/bin"].map(|bin| dir.join(bin))).filter(|bin| bin.is_dir()).collect()
}

/// conda 每建一个环境，就在这个文件里添一行它的位置。
pub fn conda_envs(home: &Path) -> Vec<PathBuf> {
    let text = fs::read_to_string(home.join(".conda/environments.txt")).unwrap_or_default();
    text.lines()
        .map(str::trim)
        .filter(|l| l.starts_with('/') || Path::new(l).is_absolute())
        .map(|l| sys::real_path(Path::new(l)))
        .collect()
}

/// 管理器的根目录：环境变量指定的，或默认的位置。
pub fn home_of(name: &str, env: Env, home: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let pick_existing = |first: &str, fallback: &str| {
            let candidate = home.join(first);
            if candidate.exists() { candidate } else { home.join(fallback) }
        };
        match name {
            "nvm" | "nvm-windows" => {
                return env("NVM_HOME")
                    .or_else(|| env("NVM_DIR"))
                    .unwrap_or_else(|| pick_existing("AppData/Local/nvm", "AppData/Roaming/nvm"));
            }
            "fnm" => {
                return env("FNM_DIR").unwrap_or_else(|| pick_existing("AppData/Local/fnm", "AppData/Roaming/fnm"));
            }
            "volta" => return env("VOLTA_HOME").unwrap_or_else(|| home.join("AppData/Local/Volta")),
            "pnpm" => return env("PNPM_HOME").unwrap_or_else(|| home.join("AppData/Local/pnpm")),
            "mise" => return env("MISE_DATA_DIR").unwrap_or_else(|| home.join("AppData/Local/mise")),
            "pyenv" | "pyenv-win" => {
                return env("PYENV")
                    .or_else(|| env("PYENV_HOME"))
                    .or_else(|| env("PYENV_ROOT"))
                    .unwrap_or_else(|| home.join(".pyenv/pyenv-win"));
            }
            "scoop" => return env("SCOOP").unwrap_or_else(|| home.join("scoop")),
            "uv" => {
                return env("UV_PYTHON_INSTALL_DIR")
                    .and_then(|p| p.parent().map(Path::to_owned))
                    .unwrap_or_else(|| pick_existing("AppData/Local/uv", "AppData/Roaming/uv"));
            }
            _ => {}
        }
    }
    let found = HOMES.iter().find(|(n, ..)| *n == name);
    let (_, var, place) = found.copied().unwrap_or((name, "", name));
    env(var).unwrap_or_else(|| home.join(place))
}

const BUNDLED: &[&str] = &[
    "/jbr",
    "/android-studio",
    "/JetBrains/",
    "/.vscode",
    "/.cursor",
    "/.windsurf",
    "/resources/app",
    "/extensions/",
    "/snap/",
    "/flatpak/",
    "/bundledpython",
    "/ms-playwright",
    "/libreoffice/",
    "/eclipse/",
    "/aws-cli/",
];
/// 应用私有运行时的惯用位置：Omnibus 的 embedded、jpackage 的 lib/runtime。
const PRIVATE: &[&str] = &["/runtimes/", "/lib/runtime/", "/embedded/"];
const TEMP: &[&str] = &[
    "/tmp/",
    "/var/tmp/",
    "/Downloads/",
    "/下载/",
    "/.cache/",
    "/.Trash",
    "/Trash/",
    "/AppData/Local/Temp/",
    "/Windows/Temp/",
];
const PROJECT_MARKS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "package.json",
    "pyproject.toml",
    "setup.py",
    "requirements.txt",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "Cargo.toml",
    "go.mod",
];
/// 什么都往里放的目录。有人在这里误跑过一次 `npm install`，也不能说它是个项目。
const COMMON: &[&str] = &["/", "/home", "/media", "/mnt", "/opt", "/srv", "/usr", "/usr/local", "/var"];

/// `dir` 在哪个项目里，它自己就是的也算。
///
/// 克隆来的仓库、解压的源码里什么都可以有：自称是 Node 的程序，长得和 nvm 一模一样的目录。那些不是用户装的。
fn project<'a>(dir: &'a Path, home: &Path) -> Option<&'a Path> {
    let is_win_common = |dir: &Path| {
        dir.parent().is_none()
            || [r"C:\Users", r"C:\Program Files", r"C:\Program Files (x86)", r"C:\ProgramData", r"C:\Windows"]
                .iter()
                .any(|c| dir.as_os_str().eq_ignore_ascii_case(c))
    };
    let common = |dir: &Path| {
        dir == home
            || dir.parent() == Some(Path::new("/home"))
            || COMMON.iter().any(|c| dir == Path::new(c))
            || is_win_common(dir)
    };
    let mut ups = dir.ancestors().take_while(|up| !common(up));
    ups.find(|up| PROJECT_MARKS.iter().any(|mark| up.join(mark).exists()))
}

/// 装它的那个管理器的根目录。
pub fn ground(root: &Path) -> Option<PathBuf> {
    keeper(root).filter(|k| k.fits(root)).map(|k| k.ground)
}

/// 跟着某个项目来的，不是谁装的。
pub fn stray(root: &Path, home: &Path) -> bool {
    let ground = ground(root);
    let up = match &ground {
        None => Some(root),
        // Homebrew 也可以克隆到家目录里，它装的东西就在自己的仓库里，但不会提交。
        Some(cellar) if cellar.ends_with("Cellar") && brews(cellar) && !git::tracks(root) => {
            cellar.parent().and_then(Path::parent)
        }
        // nvm、pyenv 自己就是克隆来的，要从它们的上一级看起。
        Some(ground) => ground.parent(),
    };
    // 很多人把 `~/.config` 整个放进仓库，nvm 就可能在那里面。
    let usual =
        |ground: &PathBuf| USUAL.iter().any(|dir| dir.starts_with('.') && sys::real_path(&home.join(dir)) == *ground);
    up.is_some_and(|dir| project(dir, home).is_some()) && !ground.as_ref().is_some_and(usual)
}

fn brews(cellar: &Path) -> bool {
    cellar.parent().is_some_and(|up| up.join("bin/brew").exists() && up.join("Library/Homebrew").is_dir())
}

/// 在管理员放程序的地方。
///
/// root 还要看它归谁：网站的上传目录归 `www-data`，root 去运行里面的程序，就等于让网站决定 root 做什么。
pub fn installed(dir: &Path) -> bool {
    #[cfg(windows)]
    {
        let norm = dir.display().to_string().replace('\\', "/").to_ascii_lowercase();
        let bytes = norm.as_bytes();
        let after_drive = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            &norm[2..]
        } else {
            return false;
        };
        if after_drive.starts_with("/inetpub") {
            return false;
        }
        ["/program files/", "/program files (x86)/", "/programdata/chocolatey/", "/hostedtoolcache/windows/"]
            .iter()
            .any(|prefix| after_drive.starts_with(prefix))
    }
    #[cfg(unix)]
    {
        let place = SYSTEM.iter().any(|d| dir.starts_with(d)) && !dir.starts_with("/usr/local/src");
        (place || packaged(dir)) && !(sys::euid() == 0 && dir.ancestors().any(sys::is_of_service))
    }
}

/// 发行版的软件包放程序的地方。`/usr` 里别的目录放的是内容：克隆来的网站在 `/usr/share/nginx/html`，
/// 容器里的项目常常在 `/usr/src/app`、`/usr/app`。
fn packaged(dir: &Path) -> bool {
    let Ok(rest) = dir.strip_prefix("/usr") else { return false };
    let top = rest.components().next().and_then(|part| part.as_os_str().to_str());
    rest.as_os_str().is_empty() || top.is_some_and(|top| top.starts_with("lib") || top == "java")
}

/// 从根目录到这里，每一级都只有管理员改得了：是管理员放的，普通用户和他们克隆来的东西进不来。
fn guarded(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        sys::euid() != 0 && dir.ancestors().all(sys::only_root_writes)
    }
    #[cfg(windows)]
    {
        // TODO(step1): `sys/windows/host.rs` 实现 `is_elevated` 与 `only_root_writes` DACL 检查后接入。
        installed(dir)
    }
}

/// 判断归属所需的周边信息。
#[derive(Clone, Copy)]
pub struct Place<'a> {
    pub managed: &'a Path,
    pub home: &'a Path,
    /// 用户有没有亲自把它放进 PATH。
    pub on_path: bool,
    /// 见 `grounds`。
    pub grounds: &'a [PathBuf],
    /// Windows 注册表（Uninstall、PEP 514 等）中登记的安装记录；Unix 上为空切片。
    pub installers: &'a [InstallerEntry],
}

impl Place<'_> {
    /// `ground` 真的是管着 `root` 的那个管理器的，不只是路径长得像。
    fn genuine(&self, ground: &Path, root: &Path) -> bool {
        let real = sys::real_path(ground);
        // 管理员也会把仓库克隆到 /opt。管理器自己可以是克隆来的，但它装的版本不会在仓库里。
        let placed = || {
            (installed(&real) || guarded(&real))
                && real.parent().is_none_or(|up| project(up, self.home).is_none())
                && !git::tracks(root)
        };
        // 仓库里建的 conda 环境只有它自己可信，不能连着里面别的目录。
        let known = || self.grounds.contains(&real) && (real == root || !is_conda(&real));
        self.on_path || known() || placed()
    }
}

/// 管着一份安装的版本管理器。
struct Keeper {
    /// 它自己的根目录，例如 `~/.nvm`。
    ground: PathBuf,
    /// 放各个版本的目录，例如 `~/.nvm/versions/node`。
    shelf: PathBuf,
    /// 这个版本的目录名。
    dir: String,
    name: &'static str,
    /// 卸载命令模板。
    remove: &'static str,
}

impl Keeper {
    /// 在它放版本的目录往下几层之内。再深的是装在某个版本里的包带来的，不是它装的运行时。
    fn fits(&self, root: &Path) -> bool {
        root.strip_prefix(&self.shelf).is_ok_and(|rest| rest.components().count() <= 3)
    }
}

fn keeper(root: &Path) -> Option<Keeper> {
    let norm = root.display().to_string().replace('\\', "/");
    let path = format!("{}/", norm.trim_end_matches('/'));
    let lower = path.to_ascii_lowercase();
    let first = |text: &str| text.split('/').next().unwrap_or_default().to_owned();
    let join_prefix = |before: &str, rel: &str| PathBuf::from(format!("{}/{rel}", before.trim_end_matches('/')));
    let usual = MANAGERS.iter().find_map(|(mark, name, remove)| {
        let (before, after) = path.split_once(mark)?;
        let (dirs, _) = mark.rsplit_once('/')?;
        let ground = join_prefix(before, &first(&mark[1..]));
        let shelf = join_prefix(before, dirs.trim_start_matches('/'));
        Some(Keeper { ground, shelf, dir: first(after), name, remove })
    });
    let win_usual = || {
        // nvm-windows 把版本直接放在 `<NVM_HOME>/v20.11.0/node.exe`，旁边有 `settings.txt`。
        if let Some((before, after)) = lower.rsplit_once("/nvm/v")
            && after.chars().next().is_some_and(|c| c.is_ascii_digit())
        {
            let nvm_dir = &path[before.len() + 1..before.len() + "/nvm".len()];
            let ground = join_prefix(&path[..before.len()], nvm_dir);
            let dir = format!("v{}", first(&path[before.len() + "/nvm/v".len()..]));
            return Some(Keeper {
                shelf: ground.clone(),
                ground,
                dir,
                name: "nvm-windows",
                remove: "nvm uninstall {v}",
            });
        }
        if let Some(parent) = root.parent()
            && parent.join("settings.txt").is_file()
            && root
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.strip_prefix('v').is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit())))
        {
            let dir = root.file_name().unwrap_or_default().to_string_lossy().into_owned();
            return Some(Keeper {
                ground: parent.to_owned(),
                shelf: parent.to_owned(),
                dir,
                name: "nvm-windows",
                remove: "nvm uninstall {v}",
            });
        }
        WIN_MANAGERS.iter().find_map(|(mark, name, remove)| {
            let at = lower.find(mark)?;
            let before = &path[..at];
            let after = &path[at + mark.len()..];
            if *mark == "/python/pythoncore-" {
                let ground = join_prefix(before, "Python");
                let dir = format!("pythoncore-{}", first(after));
                return Some(Keeper { shelf: ground.clone(), ground, dir, name, remove });
            }
            let (dirs, _) = mark.rsplit_once('/')?;
            let top_len = first(&mark[1..]).len();
            let ground = join_prefix(before, &path[at + 1..at + 1 + top_len]);
            let shelf = join_prefix(before, path[at..at + dirs.len()].trim_start_matches('/'));
            Some(Keeper { ground, shelf, dir: first(after), name, remove })
        })
    };
    let renamed = || {
        RENAMED.iter().find_map(|(inside, sign, like)| {
            let (at, _) = path.match_indices(inside).find(|(at, _)| Path::new(&path[..*at]).join(sign).exists())?;
            let (_, name, remove) = MANAGERS.iter().find(|(mark, ..)| mark == like)?;
            let end = at + inside.len();
            Some(Keeper {
                ground: path[..at].into(),
                shelf: path[..end - 1].into(),
                dir: first(&path[end..]),
                name,
                remove,
            })
        })
    };
    usual.or_else(win_usual).or_else(renamed)
}

/// 管理着这份安装的工具自己的目录，例如 `~/.nvm`。
pub fn territory(root: &Path, codamend: &Path) -> Option<PathBuf> {
    if root.starts_with(codamend) { Some(codamend.to_owned()) } else { Some(keeper(root)?.ground) }
}

/// 管理器放各个版本的目录：装上、卸掉一个版本，变动的都是它。
pub fn shelf(root: &Path) -> Option<PathBuf> {
    Some(keeper(root)?.shelf)
}

/// 让原来的管理器卸载它的命令，在哪都能照抄：代理和定时任务里没有加载过那些管理器，
/// 用 `--retire` 停用之后终端里也没有。管理器自己已经不在了就没有命令可给。
pub fn uninstaller(i: &Install, home: &Path) -> Option<String> {
    let command = i.owner.remove.as_deref()?;
    // 命令要加载管理器自己的脚本。跟着仓库来的，那个脚本也是仓库里的。
    if stray(&i.root, home) {
        return None;
    }
    let (name, rest) = command.split_once(' ')?;
    if ["codamend", "rm", "msiexec", "winget", "scoop", "choco", "py"].contains(&name) {
        return Some(command.to_owned());
    }
    #[cfg(windows)]
    if ["nvm", "pyenv", "fnm", "uv", "conda", "jabba", "mise"].contains(&name)
        || Path::new(name.trim_matches('"')).is_absolute()
    {
        return Some(command.to_owned());
    }
    // 它管着的根目录，和不在默认位置时要设的变量。
    let ground = keeper(&i.root).map(|k| k.ground).unwrap_or_default();
    let (root, var, usual) = match name {
        "uv" => (ground.join("python"), "UV_PYTHON_INSTALL_DIR", home.join(".local/share/uv/python")),
        "n" => (ground.parent()?.to_owned(), "N_PREFIX", "/usr/local".into()),
        "conda" => (i.root.ancestors().nth(2)?.to_owned(), "", PathBuf::new()),
        "pnpm" => (ground, "PNPM_HOME", PathBuf::new()),
        _ => {
            let (_, var, place) = HOMES.iter().find(|(n, ..)| *n == name)?;
            (ground, *var, home.join(place))
        }
    };
    let loader = LOADERS.iter().find(|(n, _)| *n == name).map(|(_, files)| files.iter().map(|f| root.join(f)));
    let (run, inside) = match loader {
        Some(mut files) => {
            let file = files.find(|f| f.is_file())?;
            let script = format!(". {}; {command}", ui::arg(&file, home));
            (format!("bash -c {}", sys::quote(Path::new(&script))), file.starts_with(&root))
        }
        None => {
            let exe = program(name, &root, home)?;
            // 系统目录里的在哪都找得到，写名字就够了。
            let plain = exe.parent().is_some_and(|dir| std::env::split_paths(sys::BASE_PATH).any(|d| d == dir));
            let shown = if plain { name.to_owned() } else { ui::arg(&exe, home) };
            (format!("{shown} {rest}"), true)
        }
    };
    let elsewhere = !var.is_empty() && !(inside && sys::real_path(&usual) == root);
    let mut set = if elsewhere { format!("{var}={} ", ui::arg(&root, home)) } else { String::new() };
    if name == "pnpm" {
        // 少了这两样它就不肯管 Node，而它们只写在交互式终端的启动脚本里。
        set += &format!("PATH={}:$PATH ", ui::arg(&root, home));
    }
    // 装在系统位置的 n、nvm 归 root 所有。
    let shut = i.root.parent().is_some_and(|dir| !sys::can_write(dir));
    Some(match (shut, elsewhere) {
        (true, true) => format!("{}env {set}{run}", sys::sudo()),
        (true, false) => format!("{}{run}", sys::sudo()),
        _ => set + &run,
    })
}

/// 管理器自己的程序。
fn program(name: &str, root: &Path, home: &Path) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let usual = [".local/bin", "bin", ".cargo/bin"].map(|d| home.join(d)).into_iter();
    let system = ["/usr/local/bin", "/usr/bin", "/home/linuxbrew/.linuxbrew/bin"].map(PathBuf::from);
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).chain(usual).chain(system).collect();
    let find = |name: &str| dirs.iter().map(|d| d.join(name)).find(|p| p.is_absolute() && sys::is_executable(p));
    // nodenv 的卸载功能在另外安装的插件里。
    if name == "nodenv" && find("nodenv-uninstall").is_none() {
        let plugins = fs::read_dir(root.join("plugins")).into_iter().flatten().flatten();
        plugins.map(|p| p.path().join("bin/nodenv-uninstall")).find(|p| sys::is_executable(p))?;
    }
    [root.join("bin").join(name), root.join(name)].into_iter().find(|p| sys::is_executable(p)).or_else(|| find(name))
}

/// 随时可能被清空的位置。
pub fn is_temp(path: &Path) -> bool {
    let path = format!("{}/", path.display());
    TEMP.iter().any(|m| path.contains(m))
}

/// 路径中有隐藏目录，说明是某个应用自己的地盘；`.local` 是用户放东西的正常位置。
pub fn is_hidden(path: &Path) -> bool {
    path.iter().filter_map(|c| c.to_str()).any(|c| c.starts_with('.') && c != ".local")
}

/// 各个应用在家目录里的地盘，按实际位置算：`~/.claude` 这样的常常是个链接，真身在数据盘上。
pub fn app_dirs(home: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(home).into_iter().flatten().flatten().map(|e| e.path());
    let hidden = entries.filter(|p| is_hidden(Path::new(p.file_name().unwrap_or_default())));
    // pipx 以前把环境直接放在 `.local` 下面。
    let more = [".local/share", ".local/state", ".local/pipx"].map(|p| home.join(p));
    hidden.chain(more).filter_map(|p| fs::canonicalize(p).ok()).filter(|p| p.is_dir() && !home.starts_with(p)).collect()
}

/// 是不是某个应用自己的地盘。项目里的隐藏目录还是项目的，不算；别的用户家里的也一样看待。
pub fn in_app_data(path: &Path, apps: &[PathBuf]) -> bool {
    let others = path.strip_prefix("/home").ok().and_then(|p| p.components().nth(1)).map(|c| c.as_os_str());
    apps.iter().any(|dir| path.starts_with(dir)) || others.is_some_and(|name| is_hidden(Path::new(name)))
}

pub fn classify(rt: Runtime, version: &Version, root: &Path, place: Place) -> Owner {
    let Place { managed, home, on_path, installers, .. } = place;
    let norm = root.display().to_string().replace('\\', "/");
    let path = format!("{}/", norm.trim_end_matches('/'));
    let own = |kind, name: &str| Owner { kind, name: name.to_owned(), remove: None };
    if is_store_stub(root) {
        return own(OwnerKind::Stub, "Microsoft Store 占位程序");
    }
    // 普通用户把同事的目录放进 PATH 是自愿的；root 不行，那等于让别人随时能换掉 root 要执行的程序。
    #[cfg(unix)]
    if (!on_path || sys::euid() == 0)
        && let Some(user) = sys::other_user(root, on_path)
    {
        return own(OwnerKind::Other, &format!("用户 {user}"));
    }
    if root.starts_with(managed) {
        let remove = Some(format!("codamend uninstall {}@{version}", rt.id()));
        return Owner { kind: OwnerKind::Managed, name: "codamend".into(), remove };
    }
    // Windows 注册表里明确登记过的安装包（且不在某个克隆仓库内部）。
    if !installers.is_empty()
        && !stray(root, home)
        && let Some(entry) = installers.iter().find(|e| {
            let loc = e.install_location.display().to_string().replace('\\', "/");
            !loc.is_empty() && loc.trim_end_matches('/').eq_ignore_ascii_case(norm.trim_end_matches('/'))
        })
    {
        let (kind, name) = entry.owner_kind_and_name();
        return Owner { kind, name: name.into(), remove: entry.uninstaller_command() };
    }
    // golang.org/dl 只装在自己的家目录里，别处同名的目录不是它的，不能拿它的命令去删。
    let its_own = |k: &Keeper| k.name != "golang.org/dl" || root.starts_with(home.join("sdk"));
    if let Some(k) = keeper(root).filter(|k| k.fits(root) && its_own(k) && place.genuine(&k.ground, root)) {
        let winget_id = k.dir.split("__").next().unwrap_or(&k.dir);
        let py_tag = k.dir.strip_prefix("pythoncore-").unwrap_or(&k.dir);
        let remove = k
            .remove
            .replace("{v}", &version.to_string())
            .replace("{dir}", &k.dir)
            .replace("{winget_id}", winget_id)
            .replace("{py_tag}", py_tag);
        return Owner { remove: (!remove.is_empty()).then_some(remove), ..own(OwnerKind::Manager, k.name) };
    }
    // 新版 pnpm 放在全局的 node 是它自己的垫片，和它在同一个目录里。
    if root.join("bin/.pnpm-shim-v1-node-target").exists() && place.genuine(root, root) {
        return own(OwnerKind::Manager, "pnpm");
    }
    if BUNDLED.iter().any(|m| path.contains(m)) {
        return own(OwnerKind::Bundled, "应用自带");
    }
    if is_conda(root) {
        if let Some((_, env)) = path.trim_end_matches('/').split_once("/envs/") {
            // 装了几套 conda 时环境会重名，用路径指明是哪一个。
            let remove = Some(format!("conda env remove -y -p {}", sys::quote(root)));
            return Owner { remove, ..own(OwnerKind::Project, &format!("conda 环境 {env}")) };
        }
        if place.genuine(root, root) {
            return own(OwnerKind::Manager, "conda");
        }
    }
    if packaged(root) && installed(root) && project(root, home).is_none() {
        let tool = [("dpkg", "apt"), ("rpm", "rpm"), ("pacman", "pacman"), ("apk", "apk")]
            .iter()
            .find(|(bin, _)| Path::new("/usr/bin").join(bin).exists() || Path::new("/sbin").join(bin).exists())
            .map_or("系统", |(_, name)| name);
        return own(OwnerKind::System, tool);
    }
    if is_temp(root) {
        return own(OwnerKind::Temp, "临时目录");
    }
    // 用户自己放进 PATH、亲手登记的，只看它外面：自己编译的 Go，根目录里就有 `.git`。
    let outside = if on_path { root.parent() } else { Some(root) };
    if let Some(name) = outside.and_then(|dir| project(dir, home)).and_then(Path::file_name) {
        return own(OwnerKind::Project, &format!("项目 {}", name.to_string_lossy()));
    }
    // Elasticsearch、Kibana 这样的软件包，在 `/usr/share` 里自带一份运行时。
    if !on_path && (is_hidden(root) || root.starts_with("/usr/share") || PRIVATE.iter().any(|m| path.contains(m))) {
        return own(OwnerKind::Bundled, "应用自带");
    }
    own(OwnerKind::Standalone, "独立安装")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn place(on_path: bool) -> Place<'static> {
        Place {
            managed: Path::new("/home/u/.codamend/installs"),
            home: Path::new("/home/u"),
            on_path,
            grounds: &[],
            installers: &[],
        }
    }
    #[cfg(unix)]
    fn at(rt: Runtime, v: &str, root: &str) -> Owner {
        let grounds = grounds(Path::new("/home/u"), &[], &[]);
        classify(rt, &Version::parse(rt, v).unwrap(), Path::new(root), Place { grounds: &grounds, ..place(false) })
    }

    #[test]
    fn keeper_preserves_root_slash_on_unix_root_and_drive_prefixes() {
        let nix = Path::new("/nix/store/abc-nodejs-20.11.0");
        assert!(keeper(nix).is_some_and(|k| k.name == "Nix" && k.fits(nix)));
        for (raw, want_name) in [
            ("D:/nvm/v20.11.0", "nvm-windows"),
            ("C:/scoop/apps/nodejs/22.11.0", "Scoop"),
            ("D:/pyenv-win/versions/3.12.6", "pyenv-win"),
        ] {
            let p = Path::new(raw);
            assert!(keeper(p).is_some_and(|k| k.name == want_name && k.fits(p)), "{raw}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn recognizes_windows_installers_managers_and_store_stubs_while_rejecting_repo_lookalikes() {
        use Runtime::*;
        let home = sys::real_path(&sys::temp_dir("win-owner"));
        let grounds_list = grounds(&home, &[], &[]);
        let installers = [
            InstallerEntry {
                install_location: PathBuf::from(r"C:\Program Files\nodejs"),
                display_name: "Node.js".into(),
                display_version: Some("22.11.0".into()),
                publisher: Some("Node.js Foundation".into()),
                key_name: "{11111111-2222-3333-4444-555555555555}".into(),
                uninstall_string: Some("MsiExec.exe /I{11111111-2222-3333-4444-555555555555}".into()),
                is_msi: true,
                is_machine_wide: true,
                managed_by: Some(WindowsPackageSource::OfficialInstaller),
            },
            InstallerEntry {
                install_location: PathBuf::from(r"C:\Program Files\Eclipse Adoptium\jdk-21.0.5.11-hotspot"),
                display_name: "Eclipse Temurin JDK".into(),
                display_version: Some("21.0.5".into()),
                publisher: Some("Eclipse Adoptium".into()),
                key_name: "{22222222-3333-4444-5555-666666666666}".into(),
                uninstall_string: None,
                is_msi: true,
                is_machine_wide: true,
                managed_by: Some(WindowsPackageSource::Winget {
                    id: "EclipseAdoptium.Temurin.21.JDK".into(),
                    product_code: Some("{22222222-3333-4444-5555-666666666666}".into()),
                }),
            },
            InstallerEntry {
                install_location: PathBuf::from(r"C:\Python312"),
                display_name: "Python 3.12.6 (64-bit)".into(),
                display_version: Some("3.12.6".into()),
                publisher: Some("Python Software Foundation".into()),
                key_name: "{33333333-4444-5555-6666-777777777777}".into(),
                uninstall_string: None,
                is_msi: false,
                is_machine_wide: true,
                managed_by: Some(WindowsPackageSource::Chocolatey {
                    packages: vec!["python3".into(), "python312".into()],
                }),
            },
        ];
        let check = |rt: Runtime, v: &str, root: &Path| {
            let p = Place {
                managed: &home.join(".codamend/installs"),
                home: &home,
                on_path: false,
                grounds: &grounds_list,
                installers: &installers,
            };
            classify(rt, &Version::parse(rt, v).unwrap(), root, p)
        };

        // 1. Microsoft Store WindowsApps 占位程序绝不可采纳，但同目录下的 winget.exe 绝不能误判为占位程序
        let stub = home.join("AppData/Local/Microsoft/WindowsApps/python.exe");
        let winget_alias = home.join("AppData/Local/Microsoft/WindowsApps/winget.exe");
        assert!(is_store_stub(&stub));
        assert!(!is_store_stub(&winget_alias));
        let stub_owner = check(Python, "3.12.0", &stub);
        assert_eq!(stub_owner.kind, OwnerKind::Stub);
        assert!(!stub_owner.adoptable());

        // 2. 官方 MSI 安装包（静默无弹窗卸载）、winget 精确 product-code 卸载与 Chocolatey 载荷+元包卸载（不带 -x）
        let msi_node = check(Node, "22.11.0", Path::new(r"C:\Program Files\nodejs"));
        assert_eq!((msi_node.kind, msi_node.name.as_str()), (OwnerKind::System, "官方安装包"));
        assert_eq!(
            msi_node.remove.as_deref(),
            Some("msiexec.exe /x \"{11111111-2222-3333-4444-555555555555}\" /qn /norestart")
        );

        let winget_jdk = check(Java, "21.0.5", Path::new(r"C:\Program Files\Eclipse Adoptium\jdk-21.0.5.11-hotspot"));
        assert_eq!((winget_jdk.kind, winget_jdk.name.as_str()), (OwnerKind::Manager, "winget"));
        assert_eq!(
            winget_jdk.remove.as_deref(),
            Some(
                "winget uninstall --product-code \"{22222222-3333-4444-5555-666666666666}\" --exact --silent --disable-interactivity --accept-source-agreements"
            )
        );

        let choco_py = check(Python, "3.12.6", Path::new(r"C:\Python312"));
        assert_eq!((choco_py.kind, choco_py.name.as_str()), (OwnerKind::Manager, "Chocolatey"));
        assert_eq!(choco_py.remove.as_deref(), Some("choco uninstall python3 python312 -y"));

        // 3. Scoop、nvm-windows、pyenv-win、Python 安装管理器
        let scoop = check(Node, "22.11.0", &home.join("scoop/apps/nodejs-lts/22.11.0"));
        assert_eq!((scoop.name.as_str(), scoop.remove.as_deref()), ("Scoop", Some("scoop uninstall nodejs-lts")));

        let nvm_win = check(Node, "20.11.0", &home.join("AppData/Roaming/nvm/v20.11.0"));
        assert_eq!((nvm_win.name.as_str(), nvm_win.remove.as_deref()), ("nvm-windows", Some("nvm uninstall 20.11.0")));

        let pyenv_win = check(Python, "3.12.6", &home.join(".pyenv/pyenv-win/versions/3.12.6"));
        assert_eq!(
            (pyenv_win.name.as_str(), pyenv_win.remove.as_deref()),
            ("pyenv-win", Some("pyenv uninstall -f 3.12.6"))
        );

        let py_mgr = check(Python, "3.13.1", &home.join("AppData/Local/Python/pythoncore-3.13-64"));
        assert_eq!(
            (py_mgr.name.as_str(), py_mgr.remove.as_deref()),
            ("Python 安装管理器", Some("py uninstall --yes 3.13-64"))
        );

        // 4. 克隆仓库内部伪造的 scoop / nvm-windows 目录必须被 genuine 拦住！
        fs::create_dir_all(home.join("repo/.git")).unwrap();
        let fake_scoop = check(Node, "22.11.0", &home.join("repo/scoop/apps/nodejs/22.11.0"));
        assert_ne!(fake_scoop.kind, OwnerKind::Manager);
        let fake_nvm = check(Node, "20.11.0", &home.join("repo/nvm/v20.11.0"));
        assert_ne!(fake_nvm.kind, OwnerKind::Manager);

        // 5. Linux 根目录 `/nix/store/...` 与 Windows 盘符根目录 `D:\nvm\...`、`C:\scoop\...`、`D:\pyenv-win\...` 均不能丢根斜杠
        let nix = Path::new("/nix/store/abc-nodejs-20.11.0");
        assert!(keeper(nix).is_some_and(|k| k.name == "Nix" && k.fits(nix)));
        for (raw, want_name) in [
            (r"D:\nvm\v20.11.0", "nvm-windows"),
            (r"C:\scoop\apps\nodejs\22.11.0", "Scoop"),
            (r"D:\pyenv-win\versions\3.12.6", "pyenv-win"),
        ] {
            let p = Path::new(raw);
            assert!(keeper(p).is_some_and(|k| k.name == want_name && k.fits(p)), "{raw}");
        }

        // 6. grounds 去重且 home_of 在 Windows 下优先返回 Windows 默认目录
        let unique_len = grounds_list.iter().collect::<std::collections::BTreeSet<_>>().len();
        assert_eq!(grounds_list.len(), unique_len, "grounds 列表不应含重复目录");
        #[cfg(windows)]
        {
            assert_eq!(home_of("fnm", &|_| None, &home), home.join("AppData/Roaming/fnm"));
            assert_eq!(home_of("volta", &|_| None, &home), home.join("AppData/Local/Volta"));
            assert_eq!(home_of("pyenv", &|_| None, &home), home.join(".pyenv/pyenv-win"));
        }

        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn recognizes_owners_and_their_uninstallers() {
        use Runtime::*;
        let cases = [
            (Node, "20.11.0", "/home/u/.nvm/versions/node/v20.11.0", "nvm", Some("nvm uninstall 20.11.0")),
            (
                Node,
                "20.11.0",
                "/home/u/.local/share/fnm/node-versions/v20.11.0/installation",
                "fnm",
                Some("fnm uninstall 20.11.0"),
            ),
            (
                Python,
                "3.12.4",
                "/home/u/.local/share/uv/python/cpython-3.12.4-linux-x86_64-gnu",
                "uv",
                Some("uv python uninstall 3.12.4"),
            ),
            (
                Java,
                "17.0.9",
                "/home/u/.sdkman/candidates/java/17.0.9-tem",
                "SDKMAN",
                Some("sdk uninstall java 17.0.9-tem"),
            ),
            (Java, "21.0.1", "/home/u/.jdks/temurin-21.0.1", "IntelliJ IDEA", None),
        ];
        for (rt, v, root, name, remove) in cases {
            let owner = at(rt, v, root);
            assert_eq!((owner.name.as_str(), owner.remove.as_deref()), (name, remove), "{root}");
            assert!(owner.adoptable());
        }
        assert_eq!(at(Java, "17", "/usr/lib/jvm/java-17-openjdk-amd64").kind, OwnerKind::System);
        assert_eq!(at(Node, "18.0.0", "/usr/local").kind, OwnerKind::Standalone);
        assert_eq!(at(Node, "18.0.0", "/home/u/.codamend/installs/node/18.0.0").kind, OwnerKind::Managed);
        assert_eq!(at(Node, "18.0.0", "/home/u/Downloads/node-v18").kind, OwnerKind::Temp);
        assert_eq!(at(Java, "17", "/opt/android-studio/jbr").kind, OwnerKind::Bundled);
        assert_eq!(at(Go, "1.26.1", "/home/u/sdk/go1.26.1").remove.as_deref(), Some("rm -rf ~/sdk/go1.26.1"));
        assert_eq!(at(Go, "1.26.1", "/opt/sdk/go1.26.1").remove, None, "不是家目录里的那份");
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_only_looks_like_a_manager_proves_nothing() {
        let home = std::fs::canonicalize(sys::temp_dir("lookalike")).unwrap();
        let put = |path: &str| {
            std::fs::create_dir_all(home.join(path).parent().unwrap()).unwrap();
            std::fs::write(home.join(path), "").unwrap();
        };
        // 克隆来的仓库里什么都可以有，包括管理器自己的脚本。
        put("work/repo/.git/HEAD");
        put("work/repo/vendor/nvm/nvm.sh");
        put("work/repo/py/conda-meta/history");
        put("work/repo/tools/libexec/pyenv");
        put("work/repo/pnpm/bin/.pnpm-shim-v1-node-target");
        put(".local/share/pnpm/bin/.pnpm-shim-v1-node-target");
        put("miniconda3/conda-meta/history");
        put("tools/conda/conda-meta/history");
        let kind = |root: &str, on_path: bool, more: &[PathBuf]| {
            let grounds = grounds(&home, &[], more);
            let place = Place { home: &home, grounds: &grounds, ..place(on_path) };
            classify(Runtime::Node, &Version::parse(Runtime::Node, "20.1.0").unwrap(), &home.join(root), place).kind
        };
        for root in [
            "work/repo/vendor/nvm/versions/node/v20.1.0",
            "work/repo/.pyenv/versions/3.12.1",
            "work/repo/tools/versions/3.12.1",
            "work/repo/py",
            "work/repo/pnpm",
        ] {
            assert_eq!(kind(root, false, &[]), OwnerKind::Temp, "{root}");
        }
        // 管理器里某个版本装的包，也可以带着这样的目录。
        let deep = ".nvm/versions/node/v20.1.0/lib/node_modules/x/.pyenv/versions/3.12.1";
        assert_ne!(kind(deep, false, &[]), OwnerKind::Manager);
        for root in [".nvm/versions/node/v20.1.0", ".pyenv/versions/3.12.1", "miniconda3", ".local/share/pnpm"] {
            assert_eq!(kind(root, false, &[]), OwnerKind::Manager, "{root}");
        }
        // 放在别处的，要用户自己用环境变量指过、放进过 PATH，或者 conda 记着它。
        let moved = "apps/nvm/versions/node/v20.1.0";
        assert_ne!(kind(moved, false, &[]), OwnerKind::Manager);
        assert_eq!(kind(moved, true, &[]), OwnerKind::Manager);
        let env = |name: &str| (name == "NVM_DIR").then(|| home.join("apps/nvm"));
        assert_eq!(kind(moved, false, &designated(&env)), OwnerKind::Manager);
        assert_ne!(kind("tools/conda", false, &[]), OwnerKind::Manager);
        let env = |name: &str| (name == "CONDA_EXE").then(|| home.join("tools/conda/bin/conda"));
        put("tools/conda/bin/conda");
        assert_eq!(kind("tools/conda", false, &designated(&env)), OwnerKind::Manager);
        put(".conda/environments.txt");
        std::fs::write(home.join(".conda/environments.txt"), format!("{}\n", home.join("tools/conda").display()))
            .unwrap();
        assert_eq!(kind("tools/conda", false, &[]), OwnerKind::Manager);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn what_a_manager_lists_is_trusted_wherever_it_is_kept() {
        let home = std::fs::canonicalize(sys::temp_dir("listed")).unwrap();
        let mkdir = |path: &str| std::fs::create_dir_all(home.join(path)).unwrap();
        let link = |at: &str, to: &str| {
            mkdir(Path::new(at).parent().unwrap().to_str().unwrap());
            std::os::unix::fs::symlink(home.join(to), home.join(at)).unwrap();
        };
        ["disk/node-18/bin", "disk/jdk-17/bin", "disk/jdk-21/bin"].iter().for_each(|dir| mkdir(dir));
        link(".local/share/mise/installs/node/18", "disk/node-18");
        link(".sdkman/candidates/java/17-local", "disk/jdk-17");
        link(".jenv/versions/21", "disk/jdk-21");
        // 放版本的目录整个挪到了大盘上，名字也换了。
        mkdir("disk/all-nodes/v20.1.0/bin");
        link(".nvm/versions/node", "disk/all-nodes");
        mkdir(".local/share/fnm/node-versions/v22.1.0/installation/bin");
        mkdir(".pyenv/versions/3.12.1/bin");
        // 虚拟环境不是一份 Python；仓库里长得像的，不是用户放进去的。
        mkdir(".pyenv/versions/web/bin");
        std::fs::write(home.join(".pyenv/versions/web/pyvenv.cfg"), "").unwrap();
        mkdir("work/repo/evil/bin");
        link("work/repo/.pyenv/versions/3.11.1", "work/repo/evil");
        // 克隆来的仓库，名字恰好叫 sdk。
        mkdir("sdk/.git");
        link("sdk/versions/node/v18.1.0", "work/repo/evil");
        let mut found = listed(&grounds(&home, &[], &[]));
        found.sort();
        let want = [
            ".jenv/versions/21/bin",
            ".local/share/fnm/node-versions/v22.1.0/installation/bin",
            ".local/share/mise/installs/node/18/bin",
            ".nvm/versions/node/v20.1.0/bin",
            ".pyenv/versions/3.12.1/bin",
            ".sdkman/candidates/java/17-local/bin",
        ];
        assert_eq!(found, want.map(|dir| home.join(dir)));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_clone_is_a_project_whatever_it_is_called_and_wherever_it_is_put() {
        // 放在临时目录里会被当成临时的，这里只看是不是项目。
        let home = std::fs::canonicalize(sys::temp_dir("clones")).unwrap();
        let put = |path: &str| {
            std::fs::create_dir_all(home.join(path).parent().unwrap()).unwrap();
            std::fs::write(home.join(path), "").unwrap();
        };
        let trusted = |root: &str| grounds(&home, &[], &[]).contains(&home.join(root));
        put("n/n/versions/node/20.1.0/bin/node");
        put("go/pkg/mod/golang.org/toolchain@v0.0.1-go1.23.4.linux-amd64/bin/go");
        put("sdk/go1.22.1/bin/go");
        assert!(trusted("n/n") && trusted("go/pkg") && trusted("sdk"));
        ["n/.git/HEAD", "go/.git/HEAD", "sdk/.git/HEAD"].iter().for_each(|p| put(p));
        assert!(!trusted("n/n") && !trusted("go/pkg") && !trusted("sdk"));
        // 带点的是管理器自己的名字，nvm、pyenv 本来就是克隆来的。
        put(".nvm/.git/HEAD");
        assert!(trusted(".nvm") && !stray(&home.join(".nvm/versions/node/v20.1.0"), &home));
        // 把 `~/.config` 整个放进仓库的；克隆来的 Homebrew，它装的东西就在自己的仓库里。
        ["homebrew/.git/HEAD", "homebrew/bin/brew", "homebrew/Library/Homebrew/brew.sh"].iter().for_each(|p| put(p));
        [".config/.git/HEAD", "fake/.git/HEAD"].iter().for_each(|p| put(p));
        let away = |root: &str| stray(&home.join(root), &home);
        assert!(!away(".config/nvm/versions/node/v20.1.0") && !away("homebrew/Cellar/node/20.1.0"));
        assert!(away("fake/Cellar/node/20.1.0") && away("fake/nvm/versions/node/v20.1.0"));
        // 用 git 管着家目录里的配置，不等于家目录是个项目。
        put(".git/HEAD");
        assert!(trusted(".nvm") && project(&home.join("jdk/jdk-17"), &home).is_none());
        // 0.1 登记过的，在仓库里的不能带着整个目录都可信。
        put("work/tool/.git/HEAD");
        put("work/tool/vendor/.nvm/nvm.sh");
        put("apps/nvm/nvm.sh");
        let known = |root: &str| {
            let owner = Owner { kind: OwnerKind::Manager, name: "nvm".into(), remove: None };
            Install { owner, ..Install::sample(Runtime::Node, "20.1.0", &home.join(root)) }
        };
        let list = ["work/tool/vendor/.nvm/versions/node/v20.1.0", "apps/nvm/versions/node/v20.1.0"].map(known);
        let grounds = grounds(&home, &list, &[]);
        assert!(!grounds.contains(&home.join("work/tool/vendor/.nvm")) && grounds.contains(&home.join("apps/nvm")));
        // 就算在 PATH 里，也不叫人去加载仓库里的 nvm.sh。
        let command = |root: &str| {
            let place = Place { managed: Path::new("/x"), home: &home, on_path: true, grounds: &[], installers: &[] };
            let i = Install::sample(Runtime::Node, "20.1.0", &home.join(root));
            uninstaller(&Install { owner: classify(i.runtime, &i.version, &i.root, place), ..i }, &home)
        };
        assert_eq!(command("work/tool/vendor/.nvm/versions/node/v20.1.0"), None);
        assert!(command("apps/nvm/versions/node/v20.1.0").is_some_and(|how| how.contains("nvm uninstall 20.1.0")));
        std::fs::remove_dir_all(home).unwrap();
        assert_eq!(project(Path::new("/usr/local"), Path::new("/root")), None);
        assert!(installed(Path::new("/opt/node")) && installed(Path::new("/usr/local/nvm")));
        for dir in ["/usr", "/usr/lib/jvm/java-17", "/usr/lib64/go", "/usr/libexec/x", "/usr/java/jdk-21"] {
            assert!(installed(Path::new(dir)), "{dir}");
        }
        for dir in ["/usr/src/app", "/usr/local/src/go", "/usr/app", "/usr/share/nginx/html/shop/node"] {
            assert!(!installed(Path::new(dir)), "{dir}");
        }
        assert_eq!(at(Runtime::Node, "20.1.0", "/usr/src/app/node").kind, OwnerKind::Standalone, "不是系统包装的");
        assert_eq!(at(Runtime::Node, "20.1.0", "/usr/share/kibana/node").kind, OwnerKind::Bundled);
    }

    #[cfg(unix)]
    #[test]
    fn a_manager_in_use_is_trusted_as_a_whole() {
        let home = std::fs::canonicalize(sys::temp_dir("behind")).unwrap();
        let put = |path: &str| {
            std::fs::create_dir_all(home.join(path).parent().unwrap()).unwrap();
            std::fs::write(home.join(path), "").unwrap();
            sys::make_executable(&home.join(path)).unwrap();
        };
        put("homebrew/Cellar/git/2.50/bin/git");
        put("homebrew/bin/git");
        put("apps/nvm/versions/node/v20.1.0/bin/node");
        put("tools/node-18/bin/node");
        let dirs = ["homebrew/bin", "apps/nvm/versions/node/v20.1.0/bin", "tools/node-18/bin"].map(|d| home.join(d));
        assert_eq!(behind(&dirs), [home.join("apps/nvm"), home.join("homebrew/Cellar")]);
        // conda 建过环境的，环境的历史里写着是哪个 conda 建的，名字里有空格也认得。
        put("my conda/conda-meta/history");
        put("work/repo/conda-meta/history");
        put(".conda/environments.txt");
        let (ml, dev) = (home.join("my conda/envs/ml"), home.join("work/repo/envs/dev"));
        std::fs::write(home.join(".conda/environments.txt"), format!("{}\n{}\n", ml.display(), dev.display())).unwrap();
        assert!(!grounds(&home, &[], &[]).contains(&home.join("my conda")), "光看位置不算");
        for env in [&ml, &dev] {
            put(env.strip_prefix(&home).unwrap().join("conda-meta/history").to_str().unwrap());
            // 仓库里提交过一份假的历史，conda 会接着往后写，以最后写的为准。
            let fake = format!("==> 1 <==\n# cmd: {0}/work/repo/bin/conda create\n", home.display());
            let real = format!("==> 2 <==\n# cmd: {}/my conda/bin/conda create -p x\n", home.display());
            std::fs::write(env.join("conda-meta/history"), fake + &real).unwrap();
        }
        let list = grounds(&home, &[], &[]);
        assert!(list.contains(&home.join("my conda")) && list.contains(&dev));
        // 在仓库里照惯例建了一个环境，仓库里别的东西不能跟着可信；环境里原来就有的也不行。
        assert!(!list.contains(&home.join("work/repo")));
        put("work/repo/envs/dev/versions/node/v20.1.0/bin/node");
        put("work/repo/envs/dev/nvm.sh");
        assert_eq!(listed(&list), Vec::<PathBuf>::new());
        let kind = |root: &Path| {
            let place = Place { home: &home, grounds: &list, ..place(false) };
            classify(Runtime::Node, &Version::parse(Runtime::Node, "20.1.0").unwrap(), root, place).kind
        };
        assert_ne!(kind(&dev.join("versions/node/v20.1.0")), OwnerKind::Manager);
        assert_eq!(kind(&home.join("my conda")), OwnerKind::Manager);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_commands_work_without_loading_the_manager() {
        let home = std::fs::canonicalize(sys::temp_dir("uninstall")).unwrap();
        let put = |path: &str| {
            std::fs::create_dir_all(home.join(path).parent().unwrap()).unwrap();
            std::fs::write(home.join(path), "").unwrap();
            sys::make_executable(&home.join(path)).unwrap();
        };
        let command = |rt: Runtime, v: &str, root: &str| {
            let root = home.join(root);
            // 改过名字的，都是用户自己用环境变量指过的。
            let more = ["x/nvm", "node", "opt/sdkman", "y/uv"].map(|dir| home.join(dir));
            let grounds = grounds(&home, &[], &more);
            let place = Place { home: &home, grounds: &grounds, ..place(false) };
            let owner = classify(rt, &Version::parse(rt, v).unwrap(), &root, place);
            uninstaller(&Install { owner, ..Install::sample(rt, v, &root) }, &home)
        };
        use Runtime::*;
        let at = home.display();
        assert_eq!(command(Node, "18.20.8", ".nvm/versions/node/v18.20.8"), None, "nvm 自己已经不在了");
        [".nvm/nvm.sh", "x/nvm/nvm.sh", ".pyenv/bin/pyenv", ".sdkman/bin/sdkman-init.sh", ".local/bin/uv"]
            .iter()
            .chain(&["n/bin/n", ".nodenv/bin/nodenv", ".local/share/pnpm/pnpm"])
            // 改过名字的根目录。nvm 自己是个仓库，不能把它当成某个项目。
            .chain(&["node/nvm.sh", "node/package.json", "opt/sdkman/bin/sdkman-init.sh"])
            .for_each(|p| put(p));
        let cases = [
            (Node, "18.20.8", ".nvm/versions/node/v18.20.8", "bash -c '. ~/.nvm/nvm.sh; nvm uninstall 18.20.8'".into()),
            (
                Node,
                "18.20.8",
                "x/nvm/versions/node/v18.20.8",
                "NVM_DIR=~/x/nvm bash -c '. ~/x/nvm/nvm.sh; nvm uninstall 18.20.8'".into(),
            ),
            (
                Node,
                "18.20.8",
                "node/versions/node/v18.20.8",
                "NVM_DIR=~/node bash -c '. ~/node/nvm.sh; nvm uninstall 18.20.8'".into(),
            ),
            (
                Node,
                "18.20.8",
                ".local/share/pnpm/nodejs/18.20.8",
                "PNPM_HOME=~/.local/share/pnpm PATH=~/.local/share/pnpm:$PATH ~/.local/share/pnpm/pnpm env remove --global 18.20.8"
                    .into(),
            ),
            (Python, "3.10.2", ".pyenv/versions/3.10.2", "~/.pyenv/bin/pyenv uninstall -f 3.10.2".into()),
            (
                Java,
                "17.0.9",
                ".sdkman/candidates/java/17.0.9-tem",
                "bash -c '. ~/.sdkman/bin/sdkman-init.sh; sdk uninstall java 17.0.9-tem'".into(),
            ),
            (
                Java,
                "17.0.9",
                "opt/sdkman/candidates/java/17.0.9-tem",
                "SDKMAN_DIR=~/opt/sdkman bash -c '. ~/opt/sdkman/bin/sdkman-init.sh; sdk uninstall java 17.0.9-tem'"
                    .into(),
            ),
            (Node, "20.1.0", "n/n/versions/node/20.1.0", "N_PREFIX=~/n ~/n/bin/n rm 20.1.0".into()),
            (Go, "1.20.1", "sdk/go1.20.1", "rm -rf ~/sdk/go1.20.1".into()),
            (
                Python,
                "3.12.4",
                "y/uv/python/cpython-3.12.4",
                format!("UV_PYTHON_INSTALL_DIR=~/y/uv/python {} python uninstall 3.12.4", uv(&home)),
            ),
        ];
        for (rt, v, root, want) in cases {
            assert_eq!(command(rt, v, root), Some(want), "{at}/{root}");
        }
        assert_eq!(command(Node, "20.1.0", ".nodenv/versions/20.1.0"), None, "没有装卸载用的插件");
        put(".nodenv/plugins/node-build/bin/nodenv-uninstall");
        let nodenv = command(Node, "20.1.0", ".nodenv/versions/20.1.0");
        assert_eq!(nodenv.as_deref(), Some("~/.nodenv/bin/nodenv uninstall -f 20.1.0"));
        std::fs::remove_dir_all(home).unwrap();
    }

    /// 开发机上可能真的装了 uv，那时用的是它。
    #[cfg(unix)]
    fn uv(home: &Path) -> String {
        let exe = program("uv", Path::new("/nonexistent"), home).unwrap();
        let system = exe.parent().is_some_and(|d| std::env::split_paths(sys::BASE_PATH).any(|p| p == d));
        if system { "uv".into() } else { ui::arg(&exe, home) }
    }

    #[cfg(unix)]
    #[test]
    fn private_runtimes_belong_to_their_app_unless_put_on_path() {
        let v = Version::parse(Runtime::Node, "24.0.0").unwrap();
        let inside = |root: &str| territory(Path::new(root), Path::new("/home/u/.codamend"));
        assert_eq!(inside("/home/u/.nvm/versions/node/v20.11.0"), Some("/home/u/.nvm".into()));
        assert_eq!(inside("/home/u/.codamend/installs/node/18.0.0"), Some("/home/u/.codamend".into()));
        assert_eq!(inside("/home/u/.local/share/uv/python/cpython-3.12.4"), Some("/home/u/.local/share/uv".into()));
        assert_eq!(inside("/opt/node-18"), None);
        let shelf = |root: &str| shelf(Path::new(root)).map(|p| p.display().to_string());
        assert_eq!(shelf("/x/nvm/versions/node/v20.1.0").as_deref(), Some("/x/nvm/versions/node"));
        assert_eq!(shelf("/x/fnm/node-versions/v20.1.0/installation").as_deref(), Some("/x/fnm/node-versions"));
        assert_eq!(shelf("/opt/node-18"), None);
        for root in ["/home/u/.someapp/runtimes/node-1", "/opt/gitlab/embedded", "/home/u/.tool/node"] {
            let kind = |on_path| classify(Runtime::Node, &v, Path::new(root), place(on_path)).kind;
            assert_eq!((kind(false), kind(true)), (OwnerKind::Bundled, OwnerKind::Standalone), "{root}");
        }
        assert_eq!(at(Runtime::Node, "24.0.0", "/home/u/.local/opt/node").kind, OwnerKind::Standalone);
    }

    #[cfg(unix)]
    #[test]
    fn copies_inside_a_project_are_not_adoptable() {
        let home = crate::sys::temp_dir("owner");
        let base = home.join("work/app");
        std::fs::create_dir_all(base.join(".tools/node")).unwrap();
        std::fs::write(base.join("package.json"), "{}").unwrap();
        let v = Version::parse(Runtime::Node, "20.1.0").unwrap();
        // 临时目录本身会命中 TEMP，这里只验证项目识别的顺序不会误判为独立安装。
        let place = Place { managed: Path::new("/x"), home: &home, on_path: false, grounds: &[], installers: &[] };
        let owner = classify(Runtime::Node, &v, &base.join(".tools/node"), place);
        assert!(!owner.adoptable());
        assert_eq!(project(&base.join(".tools/node"), &home), Some(base.as_path()));
        assert_eq!(project(&base, &home), Some(base.as_path()), "根目录自己就是仓库的也算");
        std::fs::remove_dir_all(home).unwrap();
    }
}
