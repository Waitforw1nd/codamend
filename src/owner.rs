//! 判断一份工具链是谁装的。
//!
//! 归属决定处置方式：别人装的东西只登记、不搬动，要删也交给原来的工具删。

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use crate::{
    git,
    model::{Install, Owner, OwnerKind, Runtime},
    sys, ui,
    version::Version,
};

/// Windows 上同一种运行时的分发渠道。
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
                if self.is_msi
                    && let Some(guid) = extract_msi_guid(&self.key_name)
                        .or_else(|| self.uninstall_string.as_deref().and_then(extract_msi_guid))
                {
                    Some(format!("msiexec.exe /x \"{guid}\" /qn /norestart"))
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

fn extract_msi_guid(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let rest = &text[start..];
    let end = rest.find('}')?;
    let candidate = &rest[..=end];
    let inner = &candidate[1..candidate.len() - 1];
    let parts: Vec<&str> = inner.split('-').collect();
    let lens = [8, 4, 4, 4, 12];
    let valid = parts.len() == 5
        && parts.iter().zip(lens).all(|(p, len)| p.len() == len && p.bytes().all(|b| b.is_ascii_hexdigit()));
    valid.then_some(candidate)
}

/// 判断路径是否为 `%LocalAppData%\Microsoft\WindowsApps` 下未安装的商店占位程序（`!PythonRedirector`）。
///
/// `Microsoft\WindowsApps` 下所有 MSIX 执行别名（包括真实 `winget.exe`、`wt.exe` 与已安装的商店 Python）
/// 在磁盘上都是 0 字节 `IO_REPARSE_TAG_APPEXECLINK (0x8000001B)` 文件，绝不能单凭“0 字节”把 `winget.exe` 判为占位程序。
pub fn is_store_stub(path: &Path) -> bool {
    let norm = path.display().to_string().replace('\\', "/").to_ascii_lowercase();
    if !norm.contains("/microsoft/windowsapps/") {
        return false;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_ascii_lowercase();
    let is_py_alias = matches!(name.as_str(), "python.exe" | "python3.exe" | "pythonw.exe")
        || name
            .strip_prefix("python3.")
            .and_then(|s| s.strip_suffix(".exe"))
            .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()));
    if !is_py_alias || !norm.ends_with(&format!("/microsoft/windowsapps/{name}")) {
        return false;
    }
    #[cfg(windows)]
    {
        if let Some((aumid, target)) = sys::app_exec_link_target(path) {
            let aumid_low = aumid.to_ascii_lowercase();
            let target_low = target.display().to_string().replace('\\', "/").to_ascii_lowercase();
            return aumid_low.ends_with("!pythonredirector")
                || target_low.ends_with("/appinstallerpythonredirector.exe");
        }
        // 未设置 0x8000001B 重解析点时（如单测构造的虚拟路径或 0 字节空文件），仅空文件或未落盘路径按占位处理。
        fs::metadata(path).map_or(true, |m| m.len() == 0)
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Windows 上常见版本管理器的路径特征：(归一化路径特征, 管理器名称, 卸载命令模板)。
const WIN_MANAGERS: &[(&str, &str, &str)] = &[
    ("/.pyenv/pyenv-win/versions/", "pyenv-win", "pyenv uninstall -f {dir}"),
    ("/pyenv-win/versions/", "pyenv-win", "pyenv uninstall -f {dir}"),
    ("/scoop/apps/", "Scoop", "scoop uninstall {dir}"),
    ("/chocolatey/lib/", "Chocolatey", "choco uninstall {dir} -y"),
    (
        "/microsoft/winget/packages/",
        "winget",
        "winget uninstall --product-code \"{dir}\" --exact --silent --disable-interactivity --accept-source-agreements",
    ),
    (
        "/winget/packages/",
        "winget",
        "winget uninstall --product-code \"{dir}\" --exact --silent --disable-interactivity --accept-source-agreements",
    ),
    ("/python/pythoncore-", "Python 安装管理器", "py uninstall --yes {py_tag}"),
    ("/volta/tools/image/node/", "Volta", ""),
    ("/hostedtoolcache/windows/", "CI 工具缓存", ""),
];

/// Windows 环境变量可指定的管理器根目录：(名称, 变量名, 相对家目录默认位置)。
#[cfg(windows)]
const WIN_HOMES: &[(&str, &str, &str)] = &[
    ("nvm-windows", "NVM_HOME", "AppData/Local/nvm"),
    ("pyenv-win", "PYENV", ".pyenv/pyenv-win"),
    ("pyenv-win", "PYENV_HOME", ".pyenv/pyenv-win"),
    ("pyenv-win", "PYENV_ROOT", ".pyenv/pyenv-win"),
    ("scoop", "SCOOP", "scoop"),
    ("scoop-global", "SCOOP_GLOBAL", ""),
    ("choco", "ChocolateyInstall", ""),
    ("conda", "CONDA", ""),
    ("conda", "CONDA_ROOT", ""),
    ("ci-toolcache", "RUNNER_TOOL_CACHE", ""),
    ("ci-toolcache", "AGENT_TOOLSDIRECTORY", ""),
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
    "AppData/Local/uv/data",
    "AppData/Local/uv",
    "AppData/Local/Python",
    "AppData/Local/Microsoft/WinGet",
    "AppData/Local/miniconda3",
    "AppData/Local/anaconda3",
    "AppData/Local/miniforge3",
    "AppData/Local/mambaforge",
    "AppData/Local/mamba",
    "AppData/Local/micromamba",
    "AppData/Local/conda/conda",
    ".pyenv/pyenv-win",
    "scoop",
    ".jabba",
    "Miniconda3",
    "Anaconda3",
    "miniforge3",
    "mambaforge",
];

/// Windows 系统级常见管理器根目录（需配合 `installed` / `guarded` 防伪造校验）。
#[cfg(windows)]
const WIN_SYSTEM_GROUNDS: &[&str] = &[
    r"C:\ProgramData\scoop",
    r"C:\ProgramData\chocolatey",
    r"C:\ProgramData\miniconda3",
    r"C:\ProgramData\anaconda3",
    r"C:\ProgramData\miniforge3",
    r"C:\Miniconda",
    r"C:\hostedtoolcache\windows",
    r"C:\Program Files\WinGet",
    r"C:\Program Files (x86)\WinGet",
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

/// 根目录改了名、放在别处时（`NVM_DIR=/opt/node`、开发容器的 /usr/local/sdkman、搬到 D 盘并改名的目录），按里面的样子认：
/// (放各个版本的目录, 证明是它的文件或目录, 管理器名称, 卸载命令模板)。
const RENAMED: &[(&str, &str, &str, &str)] = &[
    ("/versions/node/", "nvm.sh", "nvm", "nvm uninstall {v}"),
    ("/node-versions/", "aliases", "fnm", "fnm uninstall {v}"),
    ("/tools/image/node/", "tools/inventory", if cfg!(windows) { "Volta" } else { "volta" }, ""),
    ("/versions/", "libexec/nodenv", "nodenv", "nodenv uninstall -f {dir}"),
    ("/versions/", "libexec/pyenv", "pyenv", "pyenv uninstall -f {dir}"),
    ("/versions/", "libexec/pyenv.vbs", "pyenv-win", "pyenv uninstall -f {dir}"),
    ("/versions/", "libexec/goenv", "goenv", "goenv uninstall -f {dir}"),
    ("/candidates/java/", "bin/sdkman-init.sh", "SDKMAN", "sdk uninstall java {dir}"),
    ("/jdk/", "bin/jabba.exe", "jabba", "jabba uninstall {dir}"),
    ("/jdk/", "jabba.ps1", "jabba", "jabba uninstall {dir}"),
    ("/jdk/", "jabba.sh", "jabba", "jabba uninstall {dir}"),
    ("/gos/", "scripts/gvm", "gvm", "gvm uninstall {dir}"),
    ("/apps/", "apps/scoop", "Scoop", "scoop uninstall {dir}"),
    ("/apps/", "buckets", "Scoop", "scoop uninstall {dir}"),
    ("/installs/nodejs/", "plugins/nodejs", "asdf", "asdf uninstall nodejs {dir}"),
    ("/installs/python/", "plugins/python", "asdf", "asdf uninstall python {dir}"),
    ("/installs/java/", "plugins/java", "asdf", "asdf uninstall java {dir}"),
    ("/installs/golang/", "plugins/golang", "asdf", "asdf uninstall golang {dir}"),
    ("/installs/node/", "shims", "mise", "mise uninstall node@{dir}"),
    ("/installs/node/", "migrations", "mise", "mise uninstall node@{dir}"),
    ("/installs/python/", "shims", "mise", "mise uninstall python@{dir}"),
    ("/installs/python/", "migrations", "mise", "mise uninstall python@{dir}"),
    ("/installs/java/", "shims", "mise", "mise uninstall java@{dir}"),
    ("/installs/java/", "migrations", "mise", "mise uninstall java@{dir}"),
    ("/installs/go/", "shims", "mise", "mise uninstall go@{dir}"),
    ("/installs/go/", "migrations", "mise", "mise uninstall go@{dir}"),
    ("/tools/node/", "tools/proto", "proto", "proto uninstall node {dir} --yes"),
    ("/tools/python/", "tools/proto", "proto", "proto uninstall python {dir} --yes"),
    ("/tools/go/", "tools/proto", "proto", "proto uninstall go {dir} --yes"),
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
#[cfg(unix)]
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
    #[cfg(unix)]
    ("XDG_DATA_HOME", 0, "fnm"),
    ("XDG_DATA_HOME", 0, "pnpm"),
    ("XDG_DATA_HOME", 0, "mise"),
    #[cfg(unix)]
    ("XDG_DATA_HOME", 0, "uv"),
    ("XDG_DATA_HOME", 0, "mamba"),
    ("MISE_INSTALLS_DIR", 1, ""),
    ("UV_PYTHON_INSTALL_DIR", 1, ""),
    ("GOPATH", 0, "pkg"),
    ("GOMODCACHE", 1, ""),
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
    // pyenv、pyenv-win、nodenv、goenv、jenv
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

/// 用户用环境变量（及关联的 `settings.txt`、`config.json`）指定的管理器根目录。
pub fn designated(env: Env) -> Vec<PathBuf> {
    #[cfg(windows)]
    let extra = WIN_HOMES.iter();
    #[cfg(unix)]
    let extra = [].iter();
    let homes = HOMES.iter().chain(extra).map(|(_, var, _)| (*var, 0, ""));
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if p.parent().is_some() && !out.contains(&p) {
            out.push(p);
        }
    };
    for (var, up, rest) in homes.chain(MOVED.iter().copied()) {
        let Some(dir) = env(var).filter(|dir| dir.is_absolute()) else { continue };
        // Windows 的 `_conda.exe` 直接在基础环境根目录，只需往上一层；`Scripts\conda.exe` 与 Unix `bin/conda` 往上两层。
        if var == "CONDA_EXE"
            && dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("_conda.exe"))
        {
            if let Some(parent) = dir.parent() {
                push(sys::real_path(parent));
            }
            continue;
        }
        // `UV_PYTHON_INSTALL_DIR` 可能被设成不带 `uv\python` 层级的自定义目录（如 `D:\pythons`），本身也记入。
        if var == "UV_PYTHON_INSTALL_DIR" {
            push(sys::real_path(&dir));
        }
        if matches!(var, "RUNNER_TOOL_CACHE" | "AGENT_TOOLSDIRECTORY") && dir.join("windows").is_dir() {
            push(sys::real_path(&dir.join("windows")));
        }
        if let Some(anc) = dir.ancestors().nth(up) {
            push(sys::real_path(&anc.join(rest)));
        }
    }
    #[cfg(windows)]
    {
        // `nvm root D:\nodes` 只改 `<NVM_HOME>\settings.txt` 的 `root:`，不改 `NVM_HOME` 环境变量。
        if let Some(nvm_home) = env("NVM_HOME").filter(|d| d.is_absolute()) {
            for p in parse_nvm_settings_dirs(&nvm_home.join("settings.txt")) {
                push(p);
            }
        }
        if let Some(symlink) = env("NVM_SYMLINK").filter(|d| d.is_absolute())
            && let Some(nvm_root) = nvm_root_from_symlink(&symlink)
        {
            push(nvm_root);
        }
        if let Some(xdg) = env("XDG_CONFIG_HOME").filter(|d| d.is_absolute()) {
            for p in parse_scoop_config_dirs(&xdg.join("scoop/config.json")) {
                push(p);
            }
        }
    }
    out
}

/// 解析 `nvm-windows` 的 `settings.txt` 中 `root:`（实际存放版本的目录）及 `path:` 指向的激活链接父目录。
#[cfg(windows)]
fn parse_nvm_settings_dirs(settings_file: &Path) -> Vec<PathBuf> {
    let Some(text) = sys::read_text(settings_file) else { return Vec::new() };
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("root:") {
            if let Some(root) = sys::noted_path(trimmed[5..].trim().trim_matches(['"', '\''])) {
                out.push(root);
            }
        } else if lower.starts_with("path:")
            && let Some(sym) = sys::noted_path(trimmed[5..].trim().trim_matches(['"', '\'']))
            && let Some(root) = nvm_root_from_symlink(&sym)
        {
            out.push(root);
        }
    }
    out
}

/// 从 `NVM_SYMLINK`（如 `C:\nvm4w\nodejs` 符号链接指向 `D:\nodes\v20.18.0`）反推版本架根目录 `D:\nodes`。
#[cfg(windows)]
fn nvm_root_from_symlink(symlink: &Path) -> Option<PathBuf> {
    let target_exe = sys::real_path(&symlink.join("node.exe"));
    let ver_dir = target_exe.parent()?;
    if ver_dir == symlink {
        // `node.exe` 不存在时直接解目录本身的链接目标。
        let resolved = sys::real_path(symlink);
        if resolved != symlink && is_nvm_win_ver_name(resolved.file_name()?.to_str()?) {
            return resolved.parent().map(sys::real_path);
        }
        return None;
    }
    is_nvm_win_ver_name(ver_dir.file_name()?.to_str()?).then(|| ver_dir.parent().map(sys::real_path)).flatten()
}

fn is_nvm_win_ver_name(name: &str) -> bool {
    name.strip_prefix('v')
        .or_else(|| name.strip_prefix('V'))
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()) && rest.contains('.'))
}

/// 解析 Scoop `config.json` 中的 `root_path` 与 `global_path`（绝大多数用 `scoop config root_path D:\scoop` 搬家的用户未设 `SCOOP` 变量）。
#[cfg(windows)]
fn parse_scoop_config_dirs(config_file: &Path) -> Vec<PathBuf> {
    let Some(text) = sys::read_text(config_file) else { return Vec::new() };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else { return Vec::new() };
    let mut out = Vec::new();
    for key in ["root_path", "global_path"] {
        if let Some(raw) = doc.get(key).and_then(serde_json::Value::as_str)
            && let Some(path) = sys::noted_path(raw)
        {
            out.push(path);
        }
    }
    out
}

/// 判断给定 Scoop 应用路径是否属于全局 `SCOOP_GLOBAL` 安装（卸载需加 `--global`）。
#[cfg(windows)]
fn is_global_scoop_ground(ground: &Path, home: &Path) -> bool {
    let real = sys::real_path(ground);
    let norm = real.display().to_string().replace('\\', "/").to_ascii_lowercase();
    if norm.ends_with("/programdata/scoop") {
        return true;
    }
    if let Some(env_global) = sys::env("SCOOP_GLOBAL").map(PathBuf::from).filter(|p| p.is_absolute())
        && sys::real_path(&env_global) == real
    {
        return true;
    }
    let mut cfgs = vec![home.join(".config/scoop/config.json")];
    if let Some(xdg) = sys::env("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()) {
        cfgs.insert(0, xdg.join("scoop/config.json"));
    }
    for cfg in cfgs {
        if let Some(text) = sys::read_text(&cfg)
            && let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(raw) = doc.get("global_path").and_then(serde_json::Value::as_str)
            && sys::noted_path(raw).is_some_and(|p| p == real)
        {
            return true;
        }
    }
    false
}

/// Scoop 某应用 `apps\<pkg>` 下是否同时存在超过 1 个真实版本目录（排除 `current` 联接）。
/// `scoop uninstall <pkg>` 会一次删光所有并存版本，多版本共存时绝不能建议执行该命令卸载其中某一份。
fn scoop_has_multiple_versions(app_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(app_dir) else { return false };
    let mut versions = BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue };
        if name_str.eq_ignore_ascii_case("current") || name_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            let real = sys::real_path(&path);
            let key = if cfg!(windows) {
                real.display().to_string().replace('\\', "/").to_ascii_lowercase()
            } else {
                real.display().to_string()
            };
            versions.insert(key);
            if versions.len() > 1 {
                return true;
            }
        }
    }
    false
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
        // 原位如果是用户建的目录联接（如 `~/scoop` -> `D:\scoop-store`），目标不在某个项目内同样算数。
        (dir.starts_with('.') || dir.starts_with("AppData/") || project(&real, home).is_none()).then_some(real)
    });
    // 0.1 只看路径像不像，仓库里的也登记过。
    let known = known.iter().filter(|i| i.owner.kind == OwnerKind::Manager && !stray(&i.root, home));
    let known = known.map(|i| keeper(&i.root).map_or_else(|| i.root.clone(), |k| k.ground));
    let envs = conda_envs(home);
    let bases: Vec<PathBuf> = envs.iter().filter_map(|env| maker(env, home)).collect();
    let mut out = Vec::new();
    let mut push = |dir: PathBuf| {
        if !out.contains(&dir) {
            out.push(dir);
        }
    };
    for dir in usual.chain(known).chain(more.iter().cloned()).chain(envs).chain(bases) {
        push(dir);
    }
    #[cfg(windows)]
    {
        // 读取 Scoop 的 `~/.config/scoop/config.json` 与 nvm-windows 的 `settings.txt` 中的搬家路径。
        for p in parse_scoop_config_dirs(&home.join(".config/scoop/config.json")) {
            if project(&p, home).is_none() {
                push(p);
            }
        }
        for nvm_rel in ["AppData/Local/nvm/settings.txt", "AppData/Roaming/nvm/settings.txt"] {
            for p in parse_nvm_settings_dirs(&home.join(nvm_rel)) {
                if project(&p, home).is_none() {
                    push(p);
                }
            }
        }
        if let Some(p) = nvm_root_from_symlink(Path::new(r"C:\nvm4w\nodejs")).filter(|p| project(p, home).is_none()) {
            push(p);
        }
        for sys_dir in WIN_SYSTEM_GROUNDS {
            let p = Path::new(sys_dir);
            if p.is_dir() {
                let real = sys::real_path(p);
                if (installed(&real) || guarded(&real)) && project(&real, home).is_none() {
                    push(real);
                }
            }
        }
    }
    out
}

/// 建了这个环境的 conda 装在哪里。没有做过 `conda init` 的，只有这里看得出来。
///
/// 环境的历史里写着当时运行的是哪个 conda。不能从 `~/conda/envs/ml` 这样的位置去猜：在克隆来的仓库里
/// 照惯例 `conda create -p ./envs/dev`，整个仓库就会被当成一套 conda，里面的程序都会被运行。
fn maker(env: &Path, home: &Path) -> Option<PathBuf> {
    let text = sys::read_text(&env.join("conda-meta/history"))?;
    for line in text.lines().rev() {
        let Some(cmd) = line.strip_prefix("# cmd: ").map(str::trim) else { continue };
        // 安装器初始基础环境只有 `# cmd: constructor ...`，环境自身具备基础环境结构且不在仓库内时即为 base。
        if (cmd == "constructor" || cmd.starts_with("constructor ")) && is_conda_base(env) && !stray(env, home) {
            return Some(sys::real_path(env));
        }
        if let Some(base) = extract_conda_base_from_cmd(cmd) {
            return Some(base);
        }
    }
    None
}

fn extract_conda_base_from_cmd(cmd: &str) -> Option<PathBuf> {
    let norm = cmd.replace('\\', "/");
    let check = if cfg!(windows) { norm.to_ascii_lowercase() } else { norm.clone() };
    let makers: &[&str] = &[
        "/bin/conda ",
        "/bin/conda\"",
        "/bin/conda'",
        "/bin/conda-env ",
        "/bin/mamba ",
        "/condabin/conda ",
        "/condabin/conda.bat",
        "/condabin/mamba.bat",
        "/scripts/conda-script.py",
        "/scripts/conda-env-script.py",
        "/scripts/mamba-script.py",
        "/scripts/conda.exe",
        "/scripts/conda ",
        "/scripts/conda\"",
        "/scripts/conda'",
        "/scripts/conda-env.exe",
        "/scripts/conda-env ",
        "/scripts/mamba.exe",
        "/scripts/mamba ",
        "/library/bin/mamba.exe",
        "/library/bin/mamba ",
        "/library/bin/micromamba.exe",
        "/_conda.exe",
    ];
    let mut best: Option<usize> = None;
    for pat in makers {
        let pat_match = if cfg!(windows) {
            *pat
        } else {
            // Unix 上保持大小写精确匹配。
            if pat.starts_with("/scripts/")
                || pat.starts_with("/library/")
                || pat.ends_with(".exe")
                || pat.ends_with(".bat")
            {
                continue;
            }
            *pat
        };
        if let Some(idx) = check.find(pat_match) {
            // 若模式末尾无空格或引号，需确保后面紧跟命令参数分隔符或行尾，防误截断更长文件名。
            let after_idx = idx + pat_match.len();
            let boundary_ok = pat_match.ends_with([' ', '"', '\''])
                || after_idx == check.len()
                || matches!(check.as_bytes()[after_idx], b' ' | b'\t' | b'"' | b'\'');
            if boundary_ok {
                best = Some(best.map_or(idx, |cur| cur.min(idx)));
            }
        }
    }
    // 兼容 `# cmd: C:\...\Scripts\conda`（整行无后续参数）的情形。
    if best.is_none() && cfg!(windows) {
        for tail in ["/scripts/conda", "/scripts/mamba", "/library/bin/mamba", "/bin/conda"] {
            if check.ends_with(tail) {
                best = Some(check.len() - tail.len());
                break;
            }
        }
    }
    let at = best?;
    let raw_prefix = cmd[..at].trim().trim_start_matches(['"', '\'']);
    sys::noted_path(raw_prefix).filter(|base| is_conda(base))
}

fn is_conda(root: &Path) -> bool {
    root.join("conda-meta").is_dir()
}

fn is_conda_base(root: &Path) -> bool {
    is_conda(root)
        && (root.join("condabin").is_dir()
            || root.join("_conda.exe").is_file()
            || root.join("Scripts/conda.exe").is_file()
            || root.join("Scripts/conda-script.py").is_file()
            || root.join("Library/bin/mamba.exe").is_file()
            || root.join("bin/conda").is_file())
}

/// 用户放进 PATH 的命令是哪个管理器的，那个管理器就是他在用的，别的版本也一样可信。
/// 装在家目录里的 Homebrew、只把一个版本放进 PATH 的 nvm、Scoop 的 `current`/`shims`、`uv` 跳板都是这样。
pub fn behind(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push = |p: PathBuf| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    for dir in dirs {
        for rt in Runtime::ALL {
            let exe = dir.join(rt.exe_name());
            let real_exe = sys::real_path(&exe);
            if let Some(root) = rt.root_from_exe(&real_exe)
                && let Some(k) = keeper(&root).filter(|k| k.fits(&root))
            {
                push(k.ground);
            }
        }
        #[cfg(windows)]
        {
            for p in behind_windows_dir(dir) {
                push(p);
            }
        }
        if let Some(parent) = dir.parent()
            && let Ok(cellar) = fs::canonicalize(parent.join("Cellar"))
        {
            #[cfg(windows)]
            let cellar = sys::strip_verbatim(cellar);
            push(cellar);
        }
    }
    out
}

#[cfg(windows)]
fn behind_windows_dir(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let real_dir = sys::real_path(dir);

    // 1. Scoop：① `<scoop>\shims`（如只装了 `go` 时 PATH 里只有 `shims` 没有 `apps\...\current`）；
    //           ② `<scoop>\apps\<pkg>\current[\bin|\Scripts]`（目录本身或解开 `current` 联接后）。
    if dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("shims")) {
        if let Some(parent) = dir.parent()
            && (parent.join("apps/scoop").is_dir() || parent.join("apps").is_dir() && parent.join("buckets").is_dir())
        {
            out.push(sys::real_path(parent));
        }
        // 解析 `<shims>\*.shim` 首行 `path = "..."` 反推可能搬家到别处的 Scoop 根目录。
        for shim_name in ["go.shim", "python3.shim", "python.shim", "node.shim", "java.shim", "scoop.shim"] {
            if let Some(text) = sys::read_text(&dir.join(shim_name))
                && let Some(target) = parse_scoop_shim_target(&text)
                && let Some(k) = keeper(&target).or_else(|| target.parent().and_then(keeper))
            {
                out.push(sys::real_path(&k.ground));
            }
        }
    }
    for candidate in [dir, real_dir.as_path()] {
        for anc in candidate.ancestors().take(3) {
            if let Some(apps_dir) = anc.parent()
                && apps_dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("apps"))
                && let Some(scoop_root) = apps_dir.parent()
                && (scoop_root.join("shims").is_dir() || scoop_root.join("apps/scoop").is_dir())
            {
                out.push(sys::real_path(scoop_root));
            }
        }
    }

    // 2. `uv`：从 `.local\bin\python*.exe`（~47KB `uv.Trampoline` PE 启动器）提取内嵌 UTF-8 `UV_PYTHON_PATH` 反推搬家后的 `uv` 目录。
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(s) = name.to_str() else { continue };
            let low = s.to_ascii_lowercase();
            if low.starts_with("python")
                && low.ends_with(".exe")
                && let Some(target_py) = extract_uv_trampoline_target(&entry.path())
                && let Some(py_root) = Runtime::Python.root_from_exe(&target_py)
            {
                if let Some(k) = keeper(&py_root) {
                    out.push(sys::real_path(&k.ground));
                } else if let Some(shelf_dir) = py_root.parent() {
                    out.push(sys::real_path(shelf_dir));
                }
            }
        }
    }
    out
}

#[cfg(windows)]
fn parse_scoop_shim_target(text: &str) -> Option<PathBuf> {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case("path")
        {
            return sys::noted_path(v.trim().trim_matches(['"', '\'']));
        }
    }
    None
}

/// 免执行提取 `uv.Trampoline`（`.local\bin\python3.X.exe`）中 `UV_PYTHON_PATH` 指向的真实 `python.exe` 路径。
///
/// 先用 `LoadLibraryExW(LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE)` + `FindResourceW(RT_RCDATA, "UV_PYTHON_PATH")`
/// 纯数据映射读取 PE 资源（零代码执行）；若为单测合成的轻量模拟文件则回退扫描字节提取 UTF-8 Windows 路径。
#[cfg(windows)]
pub fn extract_uv_trampoline_target(exe: &Path) -> Option<PathBuf> {
    let meta = fs::metadata(exe).ok()?;
    // `uv.Trampoline` 仅约 47 KB，真实 `python.exe` 旁边有 `python3*.dll`，超过 1 MB 的绝非跳板。
    if !meta.is_file() || meta.len() == 0 || meta.len() > 1024 * 1024 {
        return None;
    }
    if let Some(raw) = sys::read_pe_rcdata_utf8(exe, "UV_PYTHON_PATH")
        && let Some(path) = sys::noted_path(raw.trim_matches('\0').trim())
    {
        return Some(path);
    }
    let bytes = sys::read_file(exe)?;
    extract_uv_python_path_from_bytes(&bytes).and_then(|s| sys::noted_path(&s))
}

#[cfg(windows)]
fn extract_uv_python_path_from_bytes(bytes: &[u8]) -> Option<String> {
    const ASCII_MARK: &[u8] = b"UV_PYTHON_PATH";
    const UTF16_MARK: &[u8] = b"U\0V\0_\0P\0Y\0T\0H\0O\0N\0_\0P\0A\0T\0H\0";
    let pos = bytes
        .windows(UTF16_MARK.len())
        .position(|w| w == UTF16_MARK)
        .map(|i| i + UTF16_MARK.len())
        .or_else(|| bytes.windows(ASCII_MARK.len()).position(|w| w == ASCII_MARK).map(|i| i + ASCII_MARK.len()))?;
    // 在标记附近（资源数据可能紧跟资源名之后，也可能位于同一 `.rsrc` 节前后数 KB 内）查找 `<Drive>:\...python*.exe` UTF-8 路径。
    let search_slices = [&bytes[pos..], bytes];
    for slice in search_slices {
        let mut i = 0;
        while i + 12 <= slice.len() {
            let is_drive = slice[i].is_ascii_alphabetic()
                && slice[i + 1] == b':'
                && (slice[i + 2] == b'\\' || slice[i + 2] == b'/');
            if is_drive {
                let max_end = (i + 520).min(slice.len());
                let sub = &slice[i..max_end];
                let end = sub
                    .iter()
                    .position(|&b| b < 0x20 || matches!(b, b'"' | b'\'' | b'<' | b'>' | b'|' | b'?'))
                    .unwrap_or(sub.len());
                if let Ok(text) = std::str::from_utf8(&sub[..end]) {
                    let low = text.to_ascii_lowercase();
                    if let Some(py_end) = low.find(".exe") {
                        let candidate = &text[..py_end + 4];
                        if candidate.to_ascii_lowercase().contains("python") {
                            return Some(candidate.to_owned());
                        }
                    }
                }
            }
            i += 1;
        }
    }
    None
}

/// 管理器里列着的各个版本的可执行目录，不管实际放在哪里。
///
/// 家目录小的机器上，人们会把放版本的目录整个挪到大盘上，原位留个链接；`mise link`、
/// `sdk install java 名字 目录`、`jenv add` 登记进去的，在管理器那里也只是一个链接。
pub fn listed(grounds: &[PathBuf]) -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        // conda 的各个环境里只有它自己；建在仓库里的，旁边就是仓库带来的东西。
        let grounds = grounds.iter().filter(|dir| !is_conda(dir));
        let shelves = grounds.flat_map(|dir| SHELVES.iter().map(move |shelf| dir.join(shelf)));
        let entries = shelves.flat_map(|dir| fs::read_dir(dir).into_iter().flatten().flatten()).map(|e| e.path());
        // pyenv 的插件把虚拟环境也放在这里。
        let entries = entries.filter(|dir| !dir.join("pyvenv.cfg").exists());
        entries
            .flat_map(|dir| ["bin", "installation/bin"].map(|bin| dir.join(bin)))
            .filter(|bin| bin.is_dir())
            .collect()
    }
    #[cfg(windows)]
    {
        let mut out = Vec::new();
        let mut push_entry_bins = |entry: PathBuf| {
            let Some(name) = entry.file_name().and_then(|n| n.to_str()) else { return };
            if name.starts_with('.') || !entry.is_dir() || entry.join("pyvenv.cfg").exists() {
                return;
            }
            // Windows 上 Node/Python 常无 `bin` 层（直接在版本目录或 `installation` 下），Java/Go 在 `bin`。
            for sub in ["", "bin", "installation", "installation/bin", "go/bin"] {
                let candidate = if sub.is_empty() { entry.clone() } else { entry.join(sub) };
                if candidate.is_dir() && !out.contains(&candidate) {
                    out.push(candidate);
                }
            }
        };
        for ground in grounds.iter().filter(|dir| !is_conda(dir)) {
            for shelf in SHELVES {
                for entry in fs::read_dir(ground.join(shelf)).into_iter().flatten().flatten() {
                    push_entry_bins(entry.path());
                }
            }
            // `mise` 实验态 `i\<label>-<hash>`
            if ground.join("installs").is_dir()
                || ground.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("mise"))
            {
                for entry in fs::read_dir(ground.join("i")).into_iter().flatten().flatten() {
                    push_entry_bins(entry.path());
                }
            }
            // `Scoop`：`apps\<pkg>\<ver>`（两层，跳过 `scoop` 自身与 `current`）
            if ground.join("apps").is_dir()
                && (ground.join("shims").is_dir()
                    || ground.join("apps/scoop").is_dir()
                    || ground.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("scoop")))
            {
                for app in fs::read_dir(ground.join("apps")).into_iter().flatten().flatten() {
                    if app.file_name().to_str().is_some_and(|n| n.eq_ignore_ascii_case("scoop") || n.starts_with('.')) {
                        continue;
                    }
                    for ver in fs::read_dir(app.path()).into_iter().flatten().flatten() {
                        if ver.file_name().to_str().is_some_and(|n| !n.eq_ignore_ascii_case("current")) {
                            push_entry_bins(ver.path());
                        }
                    }
                }
            }
            // CI `hostedtoolcache\windows`：`<Tool>\<Ver>\<Arch>` 三层结构
            if ground
                .display()
                .to_string()
                .replace('\\', "/")
                .to_ascii_lowercase()
                .ends_with("/hostedtoolcache/windows")
            {
                for tool in fs::read_dir(ground).into_iter().flatten().flatten() {
                    if !tool.path().is_dir() || tool.file_name().to_str().is_none_or(|n| n.starts_with('.')) {
                        continue;
                    }
                    for ver in fs::read_dir(tool.path()).into_iter().flatten().flatten() {
                        if !ver.path().is_dir() || ver.file_name().to_str().is_none_or(|n| n.starts_with('.')) {
                            continue;
                        }
                        for arch in fs::read_dir(ver.path()).into_iter().flatten().flatten() {
                            push_entry_bins(arch.path());
                        }
                    }
                }
            }
            // `nvm-windows`（根下直接放 `v<ver>`）、`pymanager`（`pythoncore-<tag>`）、自定义 `UV_PYTHON_INSTALL_DIR`（`cpython-*`/`pypy-*`）
            for entry in fs::read_dir(ground).into_iter().flatten().flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_ascii_lowercase) else { continue };
                let is_direct_ver = (is_nvm_win_ver_name(&name)
                    && (ground.join("settings.txt").is_file()
                        || ground.join("nvm.exe").is_file()
                        || ground.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("nvm"))))
                    || name.starts_with("pythoncore-")
                    || name.starts_with("cpython-")
                    || name.starts_with("pypy-");
                if is_direct_ver {
                    push_entry_bins(entry.path());
                }
            }
        }
        out
    }
}

/// conda 每建一个环境，就在这个文件里添一行它的位置。
pub fn conda_envs(home: &Path) -> Vec<PathBuf> {
    let text = sys::read_text(&home.join(".conda/environments.txt")).unwrap_or_default();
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
                if let Some(d) = env("FNM_DIR") {
                    return d;
                }
                let roaming = home.join("AppData/Roaming/fnm");
                if roaming.exists() {
                    return roaming;
                }
                for alt in [".fnm", "AppData/Local/fnm"] {
                    let p = home.join(alt);
                    if p.exists() {
                        return p;
                    }
                }
                return roaming;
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
            "scoop" => {
                if let Some(d) = env("SCOOP") {
                    return d;
                }
                if let Some(cfg_root) =
                    parse_scoop_config_dirs(&home.join(".config/scoop/config.json")).into_iter().next()
                {
                    return cfg_root;
                }
                return home.join("scoop");
            }
            "uv" => {
                return env("UV_PYTHON_INSTALL_DIR")
                    .and_then(|p| {
                        if p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("python")) {
                            p.parent().map(Path::to_owned)
                        } else {
                            Some(p)
                        }
                    })
                    .unwrap_or_else(|| pick_existing("AppData/Roaming/uv", "AppData/Local/uv"));
            }
            "jabba" => return env("JABBA_HOME").unwrap_or_else(|| home.join(".jabba")),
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

#[cfg(windows)]
const WIN_BUNDLED: &[&str] = &[
    "/android/android studio/",
    "/microsoft visual studio/",
    "/visualstudio/",
    "/common7/ide/",
    "/adobe/",
    "/amazon/awscliv2/",
    "/pymanager/",
    "/mysql/mysql workbench",
    "/mysql/mysql shell",
    "/pgadmin ",
    "/pgadmin4/",
    "/formatfactory/",
    "/wegameapps/",
    "/toolchains/llvm/prebuilt/",
    "/dependencies/node/",
    "/dependencies/python/",
    "/resources/cua_node/",
    "/resources/runtimes/",
    "/resources/runtime/",
    "/resources/app/",
    "/resources/default_app/",
    "/resources/helpers/",
    "/sandbox_runtime/bases/",
    "/codex-runtime/",
    "/codex-runtimes/",
    "/dsh-runtimes/",
    "/user data/",
];

#[cfg(windows)]
fn is_win_bundled_path(lower: &str) -> bool {
    WIN_BUNDLED.iter().any(|m| lower.contains(m)) || (lower.contains("/blender-") && lower.ends_with("/python/"))
}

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

fn is_win_common_dir(dir: &Path) -> bool {
    if dir.parent().is_none() {
        return true;
    }
    let norm = dir.display().to_string().replace('\\', "/");
    let trimmed = norm.trim_end_matches('/');
    let bytes = trimmed.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return false;
    }
    let rel = trimmed[2..].trim_start_matches('/').to_ascii_lowercase();
    if matches!(rel.as_str(), "" | "users" | "program files" | "program files (x86)" | "programdata" | "windows") {
        return true;
    }
    // `C:\Users\<用户名>` 与 Unix `/home/<用户名>` 一样是用户家目录，本身不算某个项目。
    if let Some(user_rest) = rel.strip_prefix("users/")
        && !user_rest.is_empty()
        && !user_rest.contains('/')
    {
        return true;
    }
    false
}

/// `dir` 在哪个项目里，它自己就是的也算。
///
/// 克隆来的仓库、解压的源码里什么都可以有：自称是 Node 的程序，长得和 nvm 一模一样的目录。那些不是用户装的。
fn project<'a>(dir: &'a Path, home: &Path) -> Option<&'a Path> {
    let common = |d: &Path| {
        d == home
            || d.parent() == Some(Path::new("/home"))
            || COMMON.iter().any(|c| d == Path::new(c))
            || is_win_common_dir(d)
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
    let real_root = sys::real_path(root);
    // 管理器自己可以是克隆来的，但它下载安装的版本目录绝不会提交在 git 索引里。
    if git::tracks(root) || git::tracks(&real_root) {
        return true;
    }
    let ground = ground(root).or_else(|| ground(&real_root));
    let is_ci_cache = keeper(root).or_else(|| keeper(&real_root)).is_some_and(|k| k.name == "CI 工具缓存");
    let up = match &ground {
        None => Some(real_root.as_path()),
        // CI 工具缓存本身绝非 git 仓库，从版本目录起逐级排查，既拦外层仓库也拦缓存内混入的子仓库。
        Some(_) if is_ci_cache => Some(real_root.as_path()),
        // Homebrew 也可以克隆到家目录里，它装的东西就在自己的仓库里，但不会提交。
        Some(cellar) if cellar.ends_with("Cellar") && brews(cellar) => cellar.parent().and_then(Path::parent),
        // `pyenv-win` 克隆在 `.pyenv` 仓库内，实际管理器根目录在下一层 `.pyenv\pyenv-win`。
        Some(g) if is_pyenv_win_clone(g) => g.parent().and_then(Path::parent),
        // nvm、pyenv 自己就是克隆来的，要从它们的上一级看起。
        Some(ground) => ground.parent(),
    };
    // 很多人把 `~/.config` 整个放进仓库，nvm 就可能在那里面；Windows 家目录下的 `.pyenv\pyenv-win` 与 `AppData` 同理。
    let usual = |ground: &PathBuf| {
        let real_g = sys::real_path(ground);
        #[cfg(windows)]
        let win_extra = WIN_USUAL.iter();
        #[cfg(not(windows))]
        let win_extra = [].iter();
        USUAL.iter().chain(win_extra).any(|dir| {
            (dir.starts_with('.') || dir.starts_with("AppData/")) && sys::real_path(&home.join(dir)) == real_g
        })
    };
    up.is_some_and(|dir| project(dir, home).is_some()) && !ground.as_ref().is_some_and(usual)
}

fn brews(cellar: &Path) -> bool {
    cellar.parent().is_some_and(|up| up.join("bin/brew").exists() && up.join("Library/Homebrew").is_dir())
}

fn is_pyenv_win_clone(ground: &Path) -> bool {
    let name_ok = ground.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("pyenv-win"));
    if !name_ok {
        return false;
    }
    let parent_is_dot_pyenv = ground
        .parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(".pyenv"));
    parent_is_dot_pyenv || (ground.join("libexec/pyenv.vbs").is_file() && ground.join("bin/pyenv.bat").is_file())
}

/// 在管理员放程序的地方。
///
/// root 还要看它归谁：网站的上传目录归 `www-data`（Windows 为 `C:\inetpub` 或服务账户），去运行里面的程序等于让外部决定执行什么。
pub fn installed(dir: &Path) -> bool {
    #[cfg(windows)]
    {
        installed_with_env(dir, &|k| sys::env(k).map(PathBuf::from))
    }
    #[cfg(unix)]
    {
        let place = SYSTEM.iter().any(|d| dir.starts_with(d)) && !dir.starts_with("/usr/local/src");
        (place || packaged(dir)) && !(sys::euid() == 0 && dir.ancestors().any(sys::is_of_service))
    }
}

#[cfg(windows)]
fn installed_with_env(dir: &Path, env: Env) -> bool {
    let norm = dir.display().to_string().replace('\\', "/").to_ascii_lowercase();
    let bytes = norm.as_bytes();
    let after_drive = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        &norm[2..]
    } else {
        return false;
    };
    if after_drive == "/inetpub" || after_drive.starts_with("/inetpub/") {
        return false;
    }
    // `windows-latest` 等 CI 环境通过 `RUNNER_TOOL_CACHE` / `AGENT_TOOLSDIRECTORY` 指定预装工具缓存目录：
    // 该目录建在 `C:\` 下会继承 `Authenticated Users:(M)`，以其真实存在且非 `git::tracks` 为准放行。
    if is_in_ci_toolcache(dir, env) {
        return true;
    }
    if after_drive.starts_with("/users/")
        || after_drive.starts_with("/temp/")
        || after_drive.starts_with("/tmp/")
        || after_drive.starts_with("/windows/temp/")
    {
        return false;
    }
    let with_slash = format!("{}/", after_drive.trim_end_matches('/'));
    let known_admin_prefix = [
        "/program files/",
        "/program files (x86)/",
        "/programdata/chocolatey/",
        "/programdata/scoop/",
        "/programdata/miniconda3/",
        "/programdata/miniforge3/",
        "/programdata/anaconda3/",
        "/hostedtoolcache/windows/",
        "/miniconda/",
    ]
    .iter()
    .any(|prefix| with_slash.starts_with(prefix))
        || after_drive.strip_prefix("/python").is_some_and(|rest| {
            let seg = rest.split('/').next().unwrap_or_default();
            !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit())
        });
    if !known_admin_prefix || git::tracks(dir) {
        return false;
    }
    // 目录真实存在时必须结合 DACL 校验（排除用户在非系统盘自建的可写 `D:\Program Files` 或未设 CI 变量的伪造 `hostedtoolcache`）。
    win_dacl_guarded(dir, true)
}

#[cfg(windows)]
fn resolve_existing_prefix(p: &Path) -> PathBuf {
    if p.exists() {
        return sys::real_path(p);
    }
    let mut tail = Vec::new();
    let mut cur = p;
    while !cur.exists() {
        let Some(name) = cur.file_name() else { return p.to_owned() };
        tail.push(name.to_owned());
        let Some(parent) = cur.parent() else { return p.to_owned() };
        cur = parent;
    }
    let mut out = sys::real_path(cur);
    for seg in tail.into_iter().rev() {
        out.push(seg);
    }
    out
}

#[cfg(windows)]
fn path_within_ci(child: &Path, base: &Path) -> bool {
    let c_norm = child.display().to_string().replace('\\', "/");
    let b_norm = base.display().to_string().replace('\\', "/");
    let c_trim = c_norm.trim_end_matches('/');
    let b_trim = b_norm.trim_end_matches('/');
    !b_trim.is_empty()
        && c_trim.get(..b_trim.len()).is_some_and(|s| s.eq_ignore_ascii_case(b_trim))
        && (c_trim.len() == b_trim.len() || c_trim.as_bytes().get(b_trim.len()) == Some(&b'/'))
}

#[cfg(windows)]
fn is_in_ci_toolcache(dir: &Path, env: Env) -> bool {
    let real_dir = resolve_existing_prefix(dir);
    if git::tracks(dir) || git::tracks(&real_dir) {
        return false;
    }
    for var in ["RUNNER_TOOL_CACHE", "AGENT_TOOLSDIRECTORY"] {
        let Some(tc) = env(var).filter(|p| p.is_absolute() && p.is_dir()) else { continue };
        let real_tc = sys::real_path(&tc);
        if real_tc.parent().is_none() || is_win_common_dir(&real_tc) || sys::is_of_service(&real_tc) {
            continue;
        }
        if path_within_ci(&real_dir, &real_tc) {
            let has_vcs = real_dir
                .ancestors()
                .take_while(|anc| path_within_ci(anc, &real_tc))
                .any(|anc| [".git", ".hg", ".svn"].iter().any(|m| anc.join(m).exists()));
            if !has_vcs {
                return true;
            }
        }
    }
    false
}

/// 校验 Windows 目录及其盘符根之下的各级祖先是否仅允许管理员 / SYSTEM / TrustedInstaller 写入。
///
/// 注意：Windows 的盘符根 `C:\` 默认带有 `Authenticated Users:(AD)`（允许建子文件夹但无删除他人目录权限），
/// `C:\ProgramData` 默认允许应用自建子目录，而管理员创建的 `C:\Program Files`、`C:\Python312`、`C:\ProgramData\chocolatey`
/// 自身均收紧了 DACL；普通用户克隆的 `C:\repo` 则继承了 `Authenticated Users:(M)`，会被 `only_root_writes` 准确拦截。
#[cfg(windows)]
fn win_dacl_guarded(dir: &Path, allow_virtual_under_existing_parent: bool) -> bool {
    let mut checked_any = false;
    for anc in dir.ancestors() {
        if anc.parent().is_none() {
            break;
        }
        let norm = anc.display().to_string().replace('\\', "/").to_ascii_lowercase();
        let rel = norm.get(2..).unwrap_or_default().trim_matches('/');
        if rel == "inetpub" || rel.starts_with("inetpub/") {
            return false;
        }
        // `C:\ProgramData` 根本身允许普通用户新建子目录，不能算受保护祖先，必须看其下的具体子目录自身是否锁紧 DACL。
        if rel == "programdata" {
            break;
        }
        if !anc.exists() {
            if allow_virtual_under_existing_parent {
                continue;
            } else {
                return false;
            }
        }
        if sys::is_of_service(anc) || !sys::only_root_writes(anc) {
            return false;
        }
        checked_any = true;
    }
    checked_any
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
        win_dacl_guarded(dir, false)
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
        let real_root = sys::real_path(root);
        let tracked = || git::tracks(root) || git::tracks(&real_root);
        // 管理员也会把仓库克隆到 /opt 或受保护目录。管理器自己可以是克隆来的，但它装的版本不会在仓库里。
        let placed = || {
            (installed(&real) || guarded(&real))
                && project(&real, self.home).is_none()
                && real.parent().is_none_or(|up| project(up, self.home).is_none())
                && !tracked()
        };
        // 仓库里建的 conda 环境只有它自己可信，不能连着里面别的目录；提交进 git 索引或混入 CI 缓存的仓库目录同样不算。
        let no_inner_repo =
            !real.display().to_string().replace('\\', "/").to_ascii_lowercase().ends_with("/hostedtoolcache/windows")
                || project(&real_root, self.home).is_none();
        let known =
            || self.grounds.contains(&real) && (real == real_root || !is_conda(&real)) && no_inner_repo && !tracked();
        self.on_path || known() || (no_inner_repo && placed())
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
        let strip_ci = |p: &Path, base: &Path| -> Option<usize> {
            if let Ok(rest) = p.strip_prefix(base) {
                return Some(rest.components().count());
            }
            if cfg!(windows) {
                let p_norm = p.display().to_string().replace('\\', "/");
                let b_norm = base.display().to_string().replace('\\', "/");
                let p_trim = p_norm.trim_end_matches('/');
                let b_trim = b_norm.trim_end_matches('/');
                if p_trim.len() >= b_trim.len() && p_trim[..b_trim.len()].eq_ignore_ascii_case(b_trim) {
                    let tail = &p_trim[b_trim.len()..];
                    if tail.is_empty() {
                        return Some(0);
                    }
                    if let Some(rest) = tail.strip_prefix('/') {
                        return Some(rest.split('/').filter(|s| !s.is_empty()).count());
                    }
                }
            }
            None
        };
        strip_ci(root, &self.shelf).is_some_and(|n| n <= 3)
    }
}

fn keeper(root: &Path) -> Option<Keeper> {
    let norm = root.display().to_string().replace('\\', "/");
    let path = format!("{}/", norm.trim_end_matches('/'));
    let lower = path.to_ascii_lowercase();
    let first = |text: &str| text.split('/').next().unwrap_or_default().to_owned();
    let join_prefix = |before: &str, rel: &str| {
        let joined =
            if before.is_empty() { format!("/{rel}") } else { format!("{}/{rel}", before.trim_end_matches('/')) };
        if cfg!(windows) && joined.as_bytes().get(1) == Some(&b':') {
            PathBuf::from(joined.replace('/', r"\"))
        } else {
            PathBuf::from(joined)
        }
    };

    // Windows 路径大小写不敏感，但保留原路径中的真实大小写用于 `ground`/`shelf`/`dir`。
    let find_mark = |haystack: &str, hay_low: &str, mark: &str| -> Option<usize> {
        if cfg!(windows) { hay_low.find(&mark.to_ascii_lowercase()) } else { haystack.find(mark) }
    };

    let win_usual = || {
        // 1. `nvm-windows` 把版本直接放在 `<NVM_HOME>/v20.11.0/node.exe`，或 `settings.txt` `root:` 指向的目录。
        for nvm_seg in ["/nvm/v", "/nvm4w/v", "/nvm-windows/v"] {
            if let Some(at) = lower.rfind(nvm_seg) {
                let ver_start = at + nvm_seg.len() - 1; // 指向 'v'
                let after_v = &lower[ver_start + 1..];
                if after_v.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    let before = &path[..at];
                    let nvm_dir_name = &path[at + 1..ver_start - 1];
                    let ground = join_prefix(before, nvm_dir_name);
                    let dir = first(&path[ver_start..]);
                    return Some(Keeper {
                        shelf: ground.clone(),
                        ground,
                        dir,
                        name: "nvm-windows",
                        remove: "nvm uninstall {v}",
                    });
                }
            }
        }
        if let Some(parent) = root.parent()
            && root.file_name().and_then(|n| n.to_str()).is_some_and(is_nvm_win_ver_name)
            && is_nvm_windows_root(parent)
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

        // 2. `mise` 实验态：`installs\<tool>\<ver>` 为指向 `<mise>\i\<label>-<hash>` 的目录联接。
        if let Some(k) = detect_mise_identity_store(root, &path, &lower, &join_prefix) {
            return Some(k);
        }

        // 3. `pymanager` 目录内含 `__install__.json`（包括自定义 `install_dir` 的情形）。
        if root.join("__install__.json").is_file()
            && let Some(parent) = root.parent()
            && let Some(dir_name) = root.file_name().and_then(|n| n.to_str())
        {
            return Some(Keeper {
                ground: parent.to_owned(),
                shelf: parent.to_owned(),
                dir: dir_name.to_owned(),
                name: "Python 安装管理器",
                remove: "py uninstall --yes {py_tag}",
            });
        }

        // 4. Windows 专属管理器路径模式（注意 `/.pyenv/pyenv-win/versions/` 须取两段作为 `ground`）。
        WIN_MANAGERS.iter().find_map(|(mark, name, remove)| {
            let at = lower.find(mark)?;
            let before = &path[..at];
            let after = &path[at + mark.len()..];
            if *mark == "/python/pythoncore-" {
                let py_folder = &path[at + 1..at + "/python".len()];
                let ground = join_prefix(before, py_folder);
                let dir = first(&path[at + "/python/".len()..]);
                return Some(Keeper { shelf: ground.clone(), ground, dir, name, remove });
            }
            if *mark == "/.pyenv/pyenv-win/versions/" {
                let two_segs = &path[at + 1..at + "/.pyenv/pyenv-win".len()];
                let ground = join_prefix(before, two_segs);
                let shelf = join_prefix(before, path[at + 1..at + mark.len() - 1].trim_start_matches('/'));
                return Some(Keeper { ground, shelf, dir: first(after), name, remove });
            }
            if *mark == "/microsoft/winget/packages/" {
                let two_segs = &path[at + 1..at + "/microsoft/winget".len()];
                let ground = join_prefix(before, two_segs);
                let shelf = join_prefix(before, path[at + 1..at + mark.len() - 1].trim_start_matches('/'));
                return Some(Keeper { ground, shelf, dir: first(after), name, remove });
            }
            if *mark == "/hostedtoolcache/windows/" {
                let two_segs = &path[at + 1..at + "/hostedtoolcache/windows".len()];
                let ground = join_prefix(before, two_segs);
                return Some(Keeper { shelf: ground.clone(), ground, dir: first(after), name, remove });
            }
            let (dirs, _) = mark.rsplit_once('/')?;
            let top_len = first(&mark[1..]).len();
            let ground = join_prefix(before, &path[at + 1..at + 1 + top_len]);
            let shelf = join_prefix(before, path[at + 1..at + dirs.len()].trim_start_matches('/'));
            Some(Keeper { ground, shelf, dir: first(after), name, remove })
        })
    };

    let usual = || {
        MANAGERS.iter().find_map(|(mark, name, remove)| {
            let at = find_mark(&path, &lower, mark)?;
            let before = &path[..at];
            let after = &path[at + mark.len()..];
            let (dirs, _) = mark.rsplit_once('/')?;
            let top_len = first(&mark[1..]).len();
            let ground = join_prefix(before, &path[at + 1..at + 1 + top_len]);
            let shelf = join_prefix(before, path[at + 1..at + dirs.len()].trim_start_matches('/'));
            let remove = if cfg!(windows) && *name == "uv" { "uv python uninstall {dir}" } else { *remove };
            Some(Keeper { ground, shelf, dir: first(after), name, remove })
        })
    };

    let renamed = || {
        // 自定义 `UV_PYTHON_INSTALL_DIR` 或搬家改名后的 `uv` 目录（如 `D:\uv-store\python\cpython-...` 或 `D:\uv-py\cpython-...`）。
        if let Some(dir_name) = root.file_name().and_then(|n| n.to_str()) {
            let low_dir = dir_name.to_ascii_lowercase();
            if (low_dir.starts_with("cpython-") || low_dir.starts_with("pypy-"))
                && let Some(shelf) = root.parent()
            {
                let shelf_is_python =
                    shelf.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("python"));
                if shelf_is_python
                    && let Some(ground) = shelf.parent()
                    && (shelf.join(".lock").exists()
                        || shelf.join(".gitignore").exists()
                        || ground.join("tools").is_dir())
                {
                    return Some(Keeper {
                        ground: ground.to_owned(),
                        shelf: shelf.to_owned(),
                        dir: dir_name.to_owned(),
                        name: "uv",
                        remove: if cfg!(windows) { "uv python uninstall {dir}" } else { "uv python uninstall {v}" },
                    });
                }
                if !shelf_is_python && (shelf.join(".lock").exists() || is_designated_uv_shelf(shelf)) {
                    return Some(Keeper {
                        ground: shelf.to_owned(),
                        shelf: shelf.to_owned(),
                        dir: dir_name.to_owned(),
                        name: "uv",
                        remove: if cfg!(windows) { "uv python uninstall {dir}" } else { "uv python uninstall {v}" },
                    });
                }
            }
        }

        let search_base = if cfg!(windows) { lower.as_str() } else { path.as_str() };
        RENAMED.iter().find_map(|(inside, sign, name, remove)| {
            let pat = if cfg!(windows) { inside.to_ascii_lowercase() } else { (*inside).to_owned() };
            let (at, _) =
                search_base.match_indices(&pat).find(|(at, _)| Path::new(&path[..*at]).join(sign).exists())?;
            let end = at + inside.len();
            let raw_ground = &path[..at];
            let raw_shelf = &path[..end - 1];
            let to_pb = |s: &str| {
                if cfg!(windows) && s.as_bytes().get(1) == Some(&b':') {
                    PathBuf::from(s.replace('/', r"\"))
                } else {
                    PathBuf::from(s)
                }
            };
            Some(Keeper { ground: to_pb(raw_ground), shelf: to_pb(raw_shelf), dir: first(&path[end..]), name, remove })
        })
    };

    // Windows 专属特征（如 `/.pyenv/pyenv-win/versions/`、`Volta`）优先于通用 `MANAGERS`，再回退 `RENAMED`。
    if cfg!(windows) {
        win_usual().or_else(usual).or_else(renamed)
    } else {
        usual().or_else(win_usual).or_else(renamed)
    }
}

fn is_designated_uv_shelf(dir: &Path) -> bool {
    let Some(uv_dir) = sys::env("UV_PYTHON_INSTALL_DIR").map(PathBuf::from).filter(|p| p.is_absolute()) else {
        return false;
    };
    sys::real_path(&uv_dir) == sys::real_path(dir)
}

fn is_nvm_windows_root(parent: &Path) -> bool {
    if parent.join("settings.txt").is_file() || parent.join("nvm.exe").is_file() {
        return true;
    }
    #[cfg(windows)]
    {
        let real_parent = sys::real_path(parent);
        let mut settings_candidates = Vec::new();
        if let Some(nvm_home) = sys::env("NVM_HOME").map(PathBuf::from).filter(|p| p.is_absolute()) {
            settings_candidates.push(nvm_home.join("settings.txt"));
        }
        if let Some(home) = sys::home_dir() {
            settings_candidates.push(home.join("AppData/Local/nvm/settings.txt"));
            settings_candidates.push(home.join("AppData/Roaming/nvm/settings.txt"));
        }
        for cfg in settings_candidates {
            if parse_nvm_settings_dirs(&cfg).iter().any(|p| p == &real_parent) {
                return true;
            }
        }
        if let Some(sym) = sys::env("NVM_SYMLINK").map(PathBuf::from).filter(|p| p.is_absolute())
            && nvm_root_from_symlink(&sym).is_some_and(|p| p == real_parent)
        {
            return true;
        }
    }
    false
}

/// 识别 `mise` 实验态存储目录 `<ground>\i\<label>-<hash>`，并反查 `<ground>\installs\<tool>\<ver>` 联接还原精确 `<tool>@{dir}`。
fn detect_mise_identity_store(
    root: &Path,
    path: &str,
    lower: &str,
    join_prefix: &dyn Fn(&str, &str) -> PathBuf,
) -> Option<Keeper> {
    // 匹配 `/mise/i/<entry>` 或父目录同级存在 `installs` + (`shims` | `migrations`) 的 `<ground>/i/<entry>`。
    let (ground, shelf, store_dir) = if let Some(at) = lower.rfind("/mise/i/") {
        let before = &path[..at];
        let mise_seg = &path[at + 1..at + "/mise".len()];
        let g = join_prefix(before, mise_seg);
        let s = g.join("i");
        let after = &path[at + "/mise/i/".len()..];
        let d = after.split('/').next().unwrap_or_default().to_owned();
        (g, s, d)
    } else {
        let i_dir = root.parent()?;
        if !i_dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("i")) {
            return None;
        }
        let g = i_dir.parent()?;
        if !g.join("installs").is_dir() || (!g.join("shims").is_dir() && !g.join("migrations").is_dir()) {
            return None;
        }
        let d = root.file_name()?.to_str()?.to_owned();
        (g.to_owned(), i_dir.to_owned(), d)
    };
    if store_dir.is_empty() {
        return None;
    }

    let real_root = sys::real_path(root);
    let installs_dir = ground.join("installs");
    for (tool_dir, remove_tmpl) in [
        ("node", "mise uninstall node@{dir}"),
        ("nodejs", "mise uninstall node@{dir}"),
        ("python", "mise uninstall python@{dir}"),
        ("java", "mise uninstall java@{dir}"),
        ("go", "mise uninstall go@{dir}"),
        ("golang", "mise uninstall go@{dir}"),
    ] {
        let Ok(entries) = fs::read_dir(installs_dir.join(tool_dir)) else { continue };
        let mut matched_names: Vec<String> = entries
            .flatten()
            .filter(|e| sys::real_path(&e.path()) == real_root)
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| !name.eq_ignore_ascii_case("latest"))
            .collect();
        // 排除 `20`、`20.18` 这类短前缀别名联接，优先选最完整的版本目录名（如 `20.18.0`、`temurin-21.0.6+7.0.LTS`）。
        matched_names.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        if let Some(best_dir) = matched_names.into_iter().next() {
            return Some(Keeper { ground, shelf, dir: best_dir, name: "mise", remove: remove_tmpl });
        }
    }

    // 联接尚未建立或纯路径测试时，按目录名前缀推断工具类型，由 `classify` 用 `{v}` 补齐版本。
    let low_store = store_dir.to_ascii_lowercase();
    let remove = if low_store.starts_with("node") {
        "mise uninstall node@{v}"
    } else if low_store.starts_with("python") {
        "mise uninstall python@{v}"
    } else if low_store.starts_with("go") {
        "mise uninstall go@{v}"
    } else {
        ""
    };
    Some(Keeper { ground, shelf, dir: store_dir, name: "mise", remove })
}

/// 当用户把管理器的版本架子目录（如 `.pyenv\pyenv-win\versions` 或 `mise\installs\node\20.18.0`）单独用目录联接挪到大盘且改了名时，
/// 真实路径 `root` 上看不出管理器名字，从已确认可信的 `grounds` 各架位解开联接反查归属。
fn keeper_via_linked_grounds(root: &Path, grounds: &[PathBuf]) -> Option<Keeper> {
    let real_root = sys::real_path(root);
    for g in grounds.iter().filter(|dir| !is_conda(dir)) {
        for shelf_rel in SHELVES {
            let shelf_link = g.join(shelf_rel);
            if !shelf_link.is_dir() {
                continue;
            }
            let real_shelf = sys::real_path(&shelf_link);
            if let Ok(rest) = real_root.strip_prefix(&real_shelf)
                && !rest.as_os_str().is_empty()
                && rest.components().count() <= 3
            {
                let logical = shelf_link.join(rest);
                if let Some(mut k) = keeper(&logical) {
                    k.ground = sys::real_path(g);
                    return Some(k);
                }
            }
            // 单版本级联接（如 `mise link node@custom D:\my-node` 或 `jabba link system@17 D:\jdk17`）。
            for entry in fs::read_dir(&shelf_link).into_iter().flatten().flatten() {
                let entry_path = entry.path();
                let real_entry = sys::real_path(&entry_path);
                if let Ok(rest) = real_root.strip_prefix(&real_entry)
                    && rest.components().count() <= 2
                {
                    let logical = if rest.as_os_str().is_empty() { entry_path } else { entry_path.join(rest) };
                    if let Some(mut k) = keeper(&logical) {
                        k.ground = sys::real_path(g);
                        return Some(k);
                    }
                }
            }
        }
        #[cfg(windows)]
        if g.join("apps").is_dir() {
            let apps_link = g.join("apps");
            let real_apps = sys::real_path(&apps_link);
            if let Ok(rest) = real_root.strip_prefix(&real_apps)
                && !rest.as_os_str().is_empty()
                && rest.components().count() <= 3
            {
                let logical = apps_link.join(rest);
                if let Some(mut k) = keeper(&logical) {
                    k.ground = sys::real_path(g);
                    return Some(k);
                }
            }
        }
    }
    None
}

/// 管理着这份安装的工具自己的目录，例如 `~/.nvm`。
pub fn territory(root: &Path, codamend: &Path) -> Option<PathBuf> {
    if root.starts_with(codamend) { Some(codamend.to_owned()) } else { Some(keeper(root)?.ground) }
}

/// 管理器放各个版本的目录：装上、卸掉一个版本，变动的都是它。
pub fn shelf(root: &Path) -> Option<PathBuf> {
    Some(keeper(root)?.shelf)
}

#[cfg(windows)]
fn format_windows_jabba_uninstall(ground: &Path, dir: &str, home: &Path) -> String {
    let exe = ground.join(r"bin\jabba.exe");
    let call = ui::CommandDialect::host().call_program(&exe, home);
    let sub = if dir.starts_with("system@") { "unlink" } else { "uninstall" };
    let real_ground = sys::real_path(ground);
    let default_ground = sys::real_path(&home.join(".jabba"));
    let env_matches = sys::env("JABBA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .is_some_and(|p| sys::real_path(&p) == real_ground);
    if real_ground != default_ground && !env_matches {
        format!("$env:JABBA_HOME = {}; {call} {sub} {dir}", ui::arg(ground, home))
    } else {
        format!("{call} {sub} {dir}")
    }
}

/// 让原来的管理器卸载它的命令，在哪都能照抄：代理和定时任务里没有加载过那些管理器，
/// 用 `--retire` 停用之后终端里也没有。管理器自己已经不在了就没有命令可给。
pub fn uninstaller(i: &Install, home: &Path) -> Option<String> {
    let command = i.owner.remove.as_deref()?.trim();
    if command.is_empty() {
        return None;
    }
    // 命令要加载管理器自己的脚本。跟着仓库来的，那个脚本也是仓库里的。
    if stray(&i.root, home) {
        return None;
    }
    if let Some(k) = keeper(&i.root)
        && k.name == "Scoop"
        && scoop_has_multiple_versions(&k.shelf.join(&k.dir))
    {
        return None;
    }

    #[cfg(windows)]
    {
        if let Some(k) = keeper(&i.root)
            && k.name == "jabba"
        {
            return Some(format_windows_jabba_uninstall(&k.ground, &k.dir, home));
        }
        // Windows 下的完整静默卸载命令：包括 `& '...'`、`"C:\...\uninstaller.exe" /quiet`、`$env:...`、`msiexec.exe` 等。
        if command.starts_with("& ")
            || command.starts_with('"')
            || command.starts_with('\'')
            || command.starts_with("$env:")
        {
            return Some(command.to_owned());
        }
        let first_word = command.split_whitespace().next().unwrap_or_default();
        let stem = first_word
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(first_word)
            .trim_end_matches(".exe")
            .trim_end_matches(".EXE")
            .trim_end_matches(".bat")
            .trim_end_matches(".cmd");
        let known_cli = [
            "codamend",
            "rm",
            "msiexec",
            "winget",
            "scoop",
            "choco",
            "py",
            "pymanager",
            "nvm",
            "pyenv",
            "fnm",
            "uv",
            "conda",
            "jabba",
            "mise",
            "pnpm",
        ]
        .iter()
        .any(|k| stem.eq_ignore_ascii_case(k));
        if known_cli || Path::new(first_word).is_absolute() {
            return Some(command.to_owned());
        }
        None
    }

    #[cfg(unix)]
    {
        let (name, rest) = command.split_once(' ')?;
        if ["codamend", "rm", "msiexec", "winget", "scoop", "choco", "py"].contains(&name) {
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
}

/// 管理器自己的程序。
#[cfg(unix)]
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
    #[cfg(unix)]
    {
        let path = format!("{}/", path.display());
        TEMP.iter().any(|m| path.contains(m))
    }
    #[cfg(windows)]
    {
        // Windows 的 `%TEMP%` 常含 `ADMINI~1` 8.3 短路径且使用反斜杠，须先展开短路径并归一化分隔符。
        let check = |p: &Path| {
            let norm = format!("{}/", p.display().to_string().replace('\\', "/").trim_end_matches('/'));
            let low = norm.to_ascii_lowercase();
            TEMP.iter().any(|m| norm.contains(m) || low.contains(&m.to_ascii_lowercase()))
        };
        check(path) || check(&sys::real_path(path))
    }
}

/// 路径中有隐藏目录，说明是某个应用自己的地盘；`.local` 是用户放东西的正常位置。
pub fn is_hidden(path: &Path) -> bool {
    path.iter().filter_map(|c| c.to_str()).any(|c| c.starts_with('.') && c != ".local")
}

/// 各个应用在家目录里的地盘，按实际位置算：`~/.claude` 这样的常常是个链接，真身在数据盘上。
pub fn app_dirs(home: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(home).into_iter().flatten().flatten().map(|e| e.path());
    let hidden = entries.filter(|p| is_hidden(Path::new(p.file_name().unwrap_or_default())));
    // pipx 以前把环境直接放在 `.local` 下面；Windows 的应用数据目录在 `AppData\Roaming` 与 `AppData\Local`。
    #[cfg(unix)]
    let more = [".local/share", ".local/state", ".local/pipx"].map(|p| home.join(p));
    #[cfg(windows)]
    let more =
        [".local/share", ".local/state", ".local/pipx", "AppData/Roaming", "AppData/Local"].map(|p| home.join(p));
    let real_home = sys::real_path(home);
    hidden
        .chain(more)
        .filter(|p| p.exists())
        .map(|p| sys::real_path(&p))
        .filter(|p| p.is_dir() && !real_home.starts_with(p))
        .collect()
}

/// 是不是某个应用自己的地盘。项目里的隐藏目录还是项目的，不算；别的用户家里的也一样看待。
/// Windows 的 `%TEMP%` 物理上位于 `AppData\Local\Temp`，归临时目录（`is_temp`），不算应用私有数据目录。
pub fn in_app_data(path: &Path, apps: &[PathBuf]) -> bool {
    #[cfg(unix)]
    if apps.iter().any(|dir| path.starts_with(dir)) {
        return true;
    }
    #[cfg(windows)]
    if apps.iter().any(|dir| win_in_app_dir(path, dir)) {
        return true;
    }
    let unix_other = path.strip_prefix("/home").ok().and_then(|p| p.components().nth(1)).map(|c| c.as_os_str());
    if unix_other.is_some_and(|name| is_hidden(Path::new(name))) {
        return true;
    }
    #[cfg(windows)]
    {
        let norm = path.display().to_string().replace('\\', "/");
        if norm.as_bytes().get(1) == Some(&b':') {
            let sub = norm[2..].trim_start_matches('/');
            if sub.get(..6).is_some_and(|s| s.eq_ignore_ascii_case("users/")) {
                let mut parts = sub[6..].split('/').filter(|s| !s.is_empty());
                let _user = parts.next();
                if let Some(second) = parts.next() {
                    if is_hidden(Path::new(second)) {
                        return true;
                    }
                    if second.eq_ignore_ascii_case("appdata") {
                        let is_local_temp = parts.next().is_some_and(|third| third.eq_ignore_ascii_case("local"))
                            && parts.next().is_some_and(|fourth| fourth.eq_ignore_ascii_case("temp"));
                        if !is_local_temp {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

#[cfg(windows)]
fn win_in_app_dir(path: &Path, dir: &Path) -> bool {
    let p_norm = path.display().to_string().replace('\\', "/");
    let d_norm = dir.display().to_string().replace('\\', "/");
    let p_trim = p_norm.trim_end_matches('/');
    let d_trim = d_norm.trim_end_matches('/');
    if d_trim.is_empty() || !p_trim.get(..d_trim.len()).is_some_and(|s| s.eq_ignore_ascii_case(d_trim)) {
        return false;
    }
    let tail = &p_trim[d_trim.len()..];
    if !tail.is_empty() && !tail.starts_with('/') {
        return false;
    }
    if d_trim.to_ascii_lowercase().ends_with("/appdata/local") {
        let first_rel = tail.trim_start_matches('/').split('/').next().unwrap_or_default();
        if first_rel.eq_ignore_ascii_case("temp") {
            return false;
        }
    }
    true
}

fn find_matching_installer<'a>(
    installers: &'a [InstallerEntry],
    rt: Runtime,
    norm_root: &str,
) -> Option<&'a InstallerEntry> {
    let target = norm_root.trim_end_matches('/');
    installers.iter().find(|e| {
        let loc = e.install_location.display().to_string().replace('\\', "/");
        let loc_trim = loc.trim_end_matches('/');
        !loc_trim.is_empty() && loc_trim.eq_ignore_ascii_case(target) && installer_matches_runtime(e, rt)
    })
}

fn installer_matches_runtime(entry: &InstallerEntry, rt: Runtime) -> bool {
    match &entry.managed_by {
        Some(WindowsPackageSource::PythonManager { .. }) => return rt == Runtime::Python,
        Some(
            WindowsPackageSource::Winget { .. }
            | WindowsPackageSource::Scoop { .. }
            | WindowsPackageSource::Chocolatey { .. }
            | WindowsPackageSource::MicrosoftStore { .. },
        ) => {}
        None | Some(WindowsPackageSource::OfficialInstaller) => {}
    }
    let raw = if entry.display_name.trim().is_empty() { &entry.key_name } else { &entry.display_name };
    let low = raw.trim().to_ascii_lowercase();
    if low.is_empty() {
        return !matches!(entry.managed_by, None | Some(WindowsPackageSource::OfficialInstaller));
    }
    // 宿主桌面软件（如 MySQL Workbench、pgAdmin、Blender、LibreOffice、FormatFactory）的 MSI 绝不能当成运行时自己的官方安装包。
    const HOST_APPS: &[&str] =
        &["mysql", "workbench", "pgadmin", "blender", "libreoffice", "formatfactory", "gimp", "qgis", "visual studio"];
    if HOST_APPS.iter().any(|app| low.contains(app)) {
        return false;
    }
    match rt {
        Runtime::Node => low.contains("node") || low.contains("io.js"),
        Runtime::Python => {
            low.contains("python") || low.contains("pypy") || low.contains("conda") || low.contains("miniforge")
        }
        Runtime::Java => [
            "java",
            "jdk",
            "jre",
            "temurin",
            "openjdk",
            "corretto",
            "zulu",
            "graal",
            "liberica",
            "sapmachine",
            "semeru",
            "dragonwell",
        ]
        .iter()
        .any(|k| low.contains(k)),
        Runtime::Go => {
            low.contains("golang")
                || low.split(|c: char| !c.is_ascii_alphanumeric()).any(|tok| tok == "go" || tok.starts_with("go1"))
        }
    }
}

pub fn classify(rt: Runtime, version: &Version, root: &Path, place: Place) -> Owner {
    let Place { managed, home, on_path, installers, .. } = place;
    let norm = root.display().to_string().replace('\\', "/");
    let path = format!("{}/", norm.trim_end_matches('/'));
    let lower = path.to_ascii_lowercase();
    let own = |kind, name: &str| Owner { kind, name: name.to_owned(), remove: None };

    // 1. WindowsApps 未安装的应用商店占位程序（`!PythonRedirector`）绝不可采纳。
    if is_store_stub(root)
        || (rt == Runtime::Python
            && lower.trim_end_matches('/').ends_with("/microsoft/windowsapps")
            && (is_store_stub(&root.join("python.exe")) || is_store_stub(&root.join("python3.exe"))))
    {
        return own(OwnerKind::Stub, "Microsoft Store 占位程序");
    }
    #[cfg(windows)]
    if rt == Runtime::Python && lower.contains("/program files/windowsapps/pythonsoftwarefoundation.python.") {
        return own(OwnerKind::System, "Microsoft Store");
    }

    // 2. 普通用户把同事的目录放进 PATH 是自愿的；root / 提权管理员不行，那等于让别人随时能换掉管理员要执行的程序。
    #[cfg(unix)]
    if (!on_path || sys::euid() == 0)
        && let Some(user) = sys::other_user(root, on_path)
    {
        return own(OwnerKind::Other, &format!("用户 {user}"));
    }
    #[cfg(windows)]
    if (!on_path || sys::is_elevated())
        && let Some(user) = sys::other_user(root, on_path)
    {
        return own(OwnerKind::Other, &format!("用户 {user}"));
    }

    // 3. codamend 自身下载管理的目录。
    if root.starts_with(managed) {
        let remove = Some(format!("codamend uninstall {}@{version}", rt.id()));
        return Owner { kind: OwnerKind::Managed, name: "codamend".into(), remove };
    }

    #[cfg(windows)]
    let entries = installers::for_lookup(installers, home);
    #[cfg(windows)]
    let installers = entries.as_ref();

    let not_stray = !stray(root, home);

    // 4. 若注册表明确记录为 `pymanager`、`winget`、`Chocolatey` 或 `Scoop` 代管，优先取其精确卸载命令
    //   （例如 `pymanager` 的 `"<pymanager.exe>" uninstall --yes --by-id "<id>"` 比目录名猜测更准）。
    if !installers.is_empty()
        && not_stray
        && let Some(entry) = find_matching_installer(installers, rt, &norm)
        && matches!(
            entry.managed_by,
            Some(
                WindowsPackageSource::PythonManager { .. }
                    | WindowsPackageSource::Winget { .. }
                    | WindowsPackageSource::Chocolatey { .. }
                    | WindowsPackageSource::Scoop { .. }
                    | WindowsPackageSource::MicrosoftStore { .. }
            )
        )
    {
        let (kind, name) = entry.owner_kind_and_name();
        return Owner { kind, name: name.into(), remove: entry.uninstaller_command() };
    }

    // 5. 各版本管理器目录特征（必须排在官方 Python PEP 514 / ARP 安装包之前，因为 `uv`、`pyenv-win -r`、`conda` 也会写 `Software\Python`！）。
    let its_own = |k: &Keeper| k.name != "golang.org/dl" || root.starts_with(home.join("sdk"));
    let matched_keeper =
        keeper(root).filter(|k| k.fits(root) && its_own(k) && place.genuine(&k.ground, root)).or_else(|| {
            keeper_via_linked_grounds(root, place.grounds).filter(|k| its_own(k) && place.genuine(&k.ground, root))
        });
    if let Some(k) = matched_keeper {
        let remove = build_keeper_remove(&k, rt, version, root, home);
        return Owner { remove, ..own(OwnerKind::Manager, k.name) };
    }

    // 新版 pnpm 放在全局的 node 是它自己的垫片，和它在同一个目录里。
    if root.join("bin/.pnpm-shim-v1-node-target").exists() && place.genuine(root, root) {
        return own(OwnerKind::Manager, "pnpm");
    }

    // 6. conda 环境与基础安装（同样必须在 PEP 514 官方安装包之前判定，防止勾选 `RegisterPython=1` 的 conda 被误判为官方 Python）。
    if is_conda(root) {
        if let Some(env_name) = split_conda_envs_name(&path) {
            let remove = Some(build_conda_env_remove(root, home, &place));
            return Owner { remove, ..own(OwnerKind::Project, &format!("conda 环境 {env_name}")) };
        }
        if place.genuine(root, root) {
            return own(OwnerKind::Manager, "conda");
        }
    }

    // 7. IDE、Web 服务目录（`<Drive>:\inetpub`）或服务账户目录（`IUSR`/`NETWORK SERVICE` 等）绝不作为独立安装推荐给用户。
    #[cfg(windows)]
    if !on_path && is_win_inetpub_or_service(root, &lower) {
        return own(OwnerKind::Bundled, "应用自带");
    }

    let is_bundled =
        BUNDLED.iter().any(|m| path.contains(m) || (cfg!(windows) && lower.contains(&m.to_ascii_lowercase()))) || {
            #[cfg(windows)]
            {
                is_win_bundled_path(&lower)
            }
            #[cfg(not(windows))]
            {
                false
            }
        };
    if !on_path && is_bundled {
        return own(OwnerKind::Bundled, "应用自带");
    }

    // 8. Windows 官方 `.msi` / WiX Burn `.exe` 安装包（不在仓库内部）。
    if !installers.is_empty()
        && not_stray
        && let Some(entry) = find_matching_installer(installers, rt, &norm)
    {
        let (kind, name) = entry.owner_kind_and_name();
        return Owner { kind, name: name.into(), remove: entry.uninstaller_command() };
    }

    if is_bundled {
        return own(OwnerKind::Bundled, "应用自带");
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
    let is_private =
        PRIVATE.iter().any(|m| path.contains(m) || (cfg!(windows) && lower.contains(&m.to_ascii_lowercase())));
    if !on_path && (is_hidden(root) || root.starts_with("/usr/share") || is_private) {
        return own(OwnerKind::Bundled, "应用自带");
    }
    own(OwnerKind::Standalone, "独立安装")
}

#[cfg(windows)]
fn is_win_inetpub_or_service(root: &Path, lower_with_slash: &str) -> bool {
    let b = lower_with_slash.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && lower_with_slash[2..].starts_with("/inetpub/") {
        return true;
    }
    root.exists() && sys::is_of_service(root)
}

fn build_keeper_remove(k: &Keeper, _rt: Runtime, version: &Version, root: &Path, home: &Path) -> Option<String> {
    if k.name == "Scoop" {
        if scoop_has_multiple_versions(&k.shelf.join(&k.dir)) {
            return None;
        }
        #[cfg(windows)]
        if is_global_scoop_ground(&k.ground, home) {
            return Some(format!("scoop uninstall --global {}", k.dir));
        }
    }
    #[cfg(windows)]
    if k.name == "jabba" {
        return Some(format_windows_jabba_uninstall(&k.ground, &k.dir, home));
    }
    #[cfg(windows)]
    if k.name == "Python 安装管理器"
        && let Some(cmd) = pymanager_uninstall_from_json(root)
    {
        return Some(cmd);
    }
    let winget_id = k.dir.split("__").next().unwrap_or(&k.dir);
    let py_tag = k.dir.strip_prefix("pythoncore-").unwrap_or(&k.dir);
    let remove = k
        .remove
        .replace("{v}", &version.to_string())
        .replace("{dir}", &k.dir)
        .replace("{winget_id}", winget_id)
        .replace("{py_tag}", py_tag);
    let _ = (root, home);
    (!remove.is_empty()).then_some(remove)
}

#[cfg(windows)]
fn pymanager_uninstall_from_json(root: &Path) -> Option<String> {
    let text = sys::read_text(&root.join("__install__.json"))?;
    let doc: serde_json::Value = serde_json::from_str(&text).ok()?;
    if let Some(tag) = doc.get("tag").and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return Some(format!("py uninstall --yes {tag}"));
    }
    let id = doc.get("id").and_then(serde_json::Value::as_str)?.trim();
    (!id.is_empty()).then(|| format!("py uninstall --yes --by-id \"{id}\""))
}

fn split_conda_envs_name(path: &str) -> Option<&str> {
    let trimmed = path.trim_end_matches('/');
    if let Some((_, env)) = trimmed.split_once("/envs/") {
        return (!env.is_empty() && !env.contains('/')).then_some(env);
    }
    if cfg!(windows) {
        let low = trimmed.to_ascii_lowercase();
        if let Some(at) = low.find("/envs/") {
            let env = &trimmed[at + "/envs/".len()..];
            return (!env.is_empty() && !env.contains('/')).then_some(env);
        }
    }
    None
}

fn build_conda_env_remove(root: &Path, home: &Path, place: &Place) -> String {
    #[cfg(windows)]
    if let Some(base) =
        maker(root, home).or_else(|| root.ancestors().nth(2).map(Path::to_owned).filter(|b| is_conda(b)))
        && !stray(&base, home)
        && place.genuine(&base, &base)
    {
        let conda_exe = base.join(r"Scripts\conda.exe");
        if conda_exe.is_file() {
            let call = ui::CommandDialect::host().call_program(&conda_exe, home);
            return format!("{call} env remove -y -p {}", sys::quote(root));
        }
    }
    let _ = (home, place);
    format!("conda env remove -y -p {}", sys::quote(root))
}

#[cfg(windows)]
mod installers;
#[cfg(windows)]
#[allow(unused_imports)]
pub use installers::{discover_installers, system_installers};

#[cfg(test)]
mod tests;
