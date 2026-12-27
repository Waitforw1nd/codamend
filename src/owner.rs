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
        if let Some((aumid, target)) = win_imp::app_exec_link_target(path) {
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
    if let Some(raw) = win_imp::read_pe_rcdata_utf8(exe, "UV_PYTHON_PATH")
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
        if real_tc.parent().is_none() || is_win_common_dir(&real_tc) || win_imp::is_of_service(&real_tc) {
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
        if win_imp::is_of_service(anc) || !win_imp::only_root_writes(anc) {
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
    if (!on_path || win_imp::is_elevated())
        && let Some(user) = win_imp::other_user(root, on_path)
    {
        return own(OwnerKind::Other, &format!("用户 {user}"));
    }

    // 3. codamend 自身下载管理的目录。
    if root.starts_with(managed) {
        let remove = Some(format!("codamend uninstall {}@{version}", rt.id()));
        return Owner { kind: OwnerKind::Managed, name: "codamend".into(), remove };
    }

    // 准备 Windows 注册表安装项（调用方显式传入优先；未传时在 Windows 生产运行或隔离测试注册表下自动只读发现）。
    #[cfg(windows)]
    let auto_installers = if installers.is_empty() { win_reg_discovery::implicit_installers(home) } else { Vec::new() };
    #[cfg(windows)]
    let active_installers: &[InstallerEntry] = if installers.is_empty() { &auto_installers } else { installers };
    #[cfg(not(windows))]
    let active_installers: &[InstallerEntry] = installers;

    let not_stray = !stray(root, home);

    // 4. 若注册表明确记录为 `pymanager`、`winget`、`Chocolatey` 或 `Scoop` 代管，优先取其精确卸载命令
    //   （例如 `pymanager` 的 `"<pymanager.exe>" uninstall --yes --by-id "<id>"` 比目录名猜测更准）。
    if !active_installers.is_empty()
        && not_stray
        && let Some(entry) = find_matching_installer(active_installers, rt, &norm)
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
    if !active_installers.is_empty()
        && not_stray
        && let Some(entry) = find_matching_installer(active_installers, rt, &norm)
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
    root.exists() && win_imp::is_of_service(root)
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

/// Windows 下读取三处 `Uninstall`、专属厂商注册表键、`winget` `installed.db` 与 `Chocolatey` 本地账本。
#[cfg(windows)]
#[allow(unused_imports)]
pub use win_reg_discovery::{discover_installers, system_installers};

#[cfg(windows)]
mod win_reg_discovery {
    use std::{
        collections::{BTreeMap, BTreeSet},
        ffi::c_void,
        fs,
        path::{Path, PathBuf},
        ptr,
        sync::OnceLock,
    };

    use super::{Env, InstallerEntry, Runtime, WindowsPackageSource, guarded, installed, project, win_imp};
    use crate::{
        sys,
        win::registry::{PYTHON_PEP514_SUBKEYS, RegHive, RegRoot, RegValue, UNINSTALL_SUBKEYS},
    };

    /// 在正式运行（或进程设置了 `CODAMEND_TEST_REG_ROOT` 隔离测试根）且调用方未显式传入 `installers` 时，
    /// 只读发现注册表与包管理器安装记录。
    pub fn implicit_installers(home: &Path) -> Vec<InstallerEntry> {
        let Ok(reg_root) = RegRoot::from_env() else { return Vec::new() };
        #[cfg(test)]
        if !reg_root.is_redirected() {
            // 单元测试未设 `CODAMEND_TEST_REG_ROOT` 且未传 `installers` 时不隐式读取宿主机真实注册表，保持纯路径测试确定性。
            return Vec::new();
        }
        if !reg_root.is_redirected() {
            static REAL_CACHE: OnceLock<Vec<InstallerEntry>> = OnceLock::new();
            return REAL_CACHE.get_or_init(|| system_installers(home)).clone();
        }
        discover_installers(&reg_root, home, &|k| sys::env(k).map(PathBuf::from))
    }

    /// 用当前环境（自动兼容 `CODAMEND_TEST_REG_ROOT`）只读发现 Windows 注册表安装项。
    #[allow(dead_code)]
    pub fn system_installers(home: &Path) -> Vec<InstallerEntry> {
        let reg_root = RegRoot::from_env().unwrap_or_default();
        discover_installers(&reg_root, home, &|k| sys::env(k).map(PathBuf::from))
    }

    /// 只读聚合三处 `Uninstall`、厂商专属键（Node.js / PEP 514 / Java / Go）、`winget` `installed.db` 与 `Chocolatey` 账本。
    pub fn discover_installers(reg_root: &RegRoot, home: &Path, env: Env) -> Vec<InstallerEntry> {
        let node_fallbacks = read_node_vendor_keys(reg_root, home, env);
        let go_fallback = read_go_vendor_key(reg_root, home, env);
        let java_fallbacks = read_java_vendor_keys(reg_root, home, env);
        let pep514 = read_pep514_records(reg_root, home, env);

        let local_appdata = env("LOCALAPPDATA").unwrap_or_else(|| home.join("AppData/Local"));
        let winget_db = load_winget_product_codes(&local_appdata);
        let choco = load_chocolatey_ledger(home, env);

        let mut entries: Vec<InstallerEntry> = Vec::new();
        let mut seen_pymanager_locs: BTreeSet<String> = BTreeSet::new();
        let mut seen_locs: BTreeSet<String> = BTreeSet::new();

        for &(hive, subkey_base) in UNINSTALL_SUBKEYS {
            let is_machine_wide = hive == RegHive::Hklm;
            let is_wow6432 = subkey_base.to_ascii_lowercase().contains("wow6432node");
            let subkeys = win_imp::reg_list_subkeys(reg_root, hive, subkey_base).unwrap_or_default();
            for key_name in subkeys {
                let full_sub = format!(r"{subkey_base}\{key_name}");
                let Ok(vals) = win_imp::reg_read_values(reg_root, hive, &full_sub) else { continue };
                if vals.is_empty() {
                    continue;
                }
                // 过滤 `SystemComponent == 1`（如 Python Burn 拆出的 9 个子 MSI、Java Auto Updater）及 `NoRemove == 1`。
                if dword_is_one(&vals, "SystemComponent") || dword_is_one(&vals, "NoRemove") {
                    continue;
                }

                let display_name = str_val(&vals, "DisplayName", home, env).unwrap_or_default();
                let display_version = str_val(&vals, "DisplayVersion", home, env);
                let publisher = str_val(&vals, "Publisher", home, env);
                let is_msi = dword_is_one(&vals, "WindowsInstaller");
                let managed_by_pymanager = dword_is_one(&vals, "ManagedByPyManager")
                    || key_name.to_ascii_lowercase().starts_with("pymanager-");
                let winget_pkg_id = str_val(&vals, "WinGetPackageIdentifier", home, env);
                let winget_inst_type = str_val(&vals, "WinGetInstallerType", home, env);
                let bundle_provider = str_val(&vals, "BundleProviderKey", home, env);

                let mut install_loc = str_val(&vals, "InstallLocation", home, env).and_then(|s| clean_install_path(&s));

                // 1. Node.js 官方 `.msi`：`InstallLocation` 恒为空，回退 `HKLM\Software\Node.js\InstallPath` 按 `Version == DisplayVersion` 关联。
                if install_loc.is_none() && is_node_arp(&display_name) {
                    install_loc = match_node_fallback(&node_fallbacks, display_version.as_deref(), is_wow6432);
                }

                // 2. Python 传统 32 位 WiX Burn `.exe`：无 `InstallLocation`，经 PEP 514 `PythonCore\<WinVer>\InstallPath` 关联。
                if install_loc.is_none()
                    && !is_msi
                    && !managed_by_pymanager
                    && is_python_burn_arp(&display_name, publisher.as_deref(), bundle_provider.as_deref())
                {
                    install_loc = match_python_burn_pep514(
                        &pep514,
                        is_machine_wide,
                        bundle_provider.as_deref(),
                        display_version.as_deref(),
                        &display_name,
                    );
                }

                // 3. Go 官方 `.msi` 兜底：`HKCU\Software\GoProgrammingLanguage\installLocation`。
                if install_loc.is_none() && display_name.to_ascii_lowercase().starts_with("go programming language") {
                    install_loc = go_fallback.clone();
                }

                // 4. JDK / JRE 官方 `.msi` 兜底：Temurin / Microsoft OpenJDK / Oracle JavaSoft 专属键。
                if install_loc.is_none()
                    && let Some(ver) = display_version.as_deref()
                {
                    install_loc = match_java_fallback(&java_fallbacks, &display_name, publisher.as_deref(), ver);
                }

                let Some(install_location) = install_loc else { continue };
                let norm_loc = norm_key(&install_location);

                let quiet_uninstall = str_val(&vals, "QuietUninstallString", home, env);
                let raw_uninstall = str_val(&vals, "UninstallString", home, env);
                // 防弹窗铁律：非 MSI 安装包只采用 `QuietUninstallString` 或已自带无交互参数的命令。
                let uninstall_string = if is_msi || managed_by_pymanager {
                    quiet_uninstall.or(raw_uninstall)
                } else {
                    quiet_uninstall.or_else(|| raw_uninstall.filter(|s| has_silent_flag(s)))
                };

                let low_key = key_name.to_ascii_lowercase();
                let managed_by = if managed_by_pymanager {
                    let tag = display_version
                        .clone()
                        .or_else(|| {
                            install_location
                                .file_name()
                                .and_then(|n| n.to_str())
                                .and_then(|n| n.strip_prefix("pythoncore-"))
                                .map(str::to_owned)
                        })
                        .or_else(|| key_name.strip_prefix("pymanager-").map(str::to_owned))
                        .unwrap_or_default();
                    seen_pymanager_locs.insert(norm_loc.clone());
                    Some(WindowsPackageSource::PythonManager { tag, uninstall_command: uninstall_string.clone() })
                } else if winget_pkg_id.is_some()
                    || winget_inst_type.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("portable"))
                {
                    Some(WindowsPackageSource::Winget {
                        id: winget_pkg_id.unwrap_or_default(),
                        product_code: Some(key_name.clone()),
                    })
                } else if let Some(winget_id) = winget_db.get(&low_key) {
                    Some(WindowsPackageSource::Winget { id: winget_id.clone(), product_code: Some(key_name.clone()) })
                } else if let Some(packages) = choco.match_arp_or_loc(&low_key, &norm_loc) {
                    Some(WindowsPackageSource::Chocolatey { packages })
                } else {
                    Some(WindowsPackageSource::OfficialInstaller)
                };

                seen_locs.insert(norm_loc);
                entries.push(InstallerEntry {
                    install_location,
                    display_name,
                    display_version,
                    publisher,
                    key_name,
                    uninstall_string,
                    is_msi,
                    is_machine_wide,
                    managed_by,
                });
            }
        }

        // 补充仅在 PEP 514 中标记了 `ManagedByPyManager == 1` 而未出现在 `Uninstall\pymanager-*` 的条目。
        for rec in &pep514 {
            if !rec.managed_by_pymanager {
                continue;
            }
            let norm_loc = norm_key(&rec.install_location);
            if seen_pymanager_locs.contains(&norm_loc) || seen_locs.contains(&norm_loc) {
                continue;
            }
            seen_locs.insert(norm_loc);
            entries.push(InstallerEntry {
                install_location: rec.install_location.clone(),
                display_name: rec.display_name.clone().unwrap_or_else(|| format!("Python {}", rec.tag)),
                display_version: rec.version.clone().or_else(|| Some(rec.tag.clone())),
                publisher: Some("Python Software Foundation".into()),
                key_name: format!("pymanager-{}", rec.tag),
                uninstall_string: None,
                is_msi: false,
                is_machine_wide: rec.is_machine_wide,
                managed_by: Some(WindowsPackageSource::PythonManager { tag: rec.tag.clone(), uninstall_command: None }),
            });
        }

        // 补充无 ARP 登记项的外部解压型 Chocolatey 包（如 `openjdk` 的 `lib\openjdk\*.zip.txt` 记录解压至 `C:\Program Files\OpenJDK\jdk-...`）。
        for (loc, packages) in choco.external_zip_installs {
            let norm_loc = norm_key(&loc);
            if seen_locs.contains(&norm_loc) {
                continue;
            }
            seen_locs.insert(norm_loc);
            let pkg_label = packages.last().cloned().unwrap_or_else(|| "chocolatey".into());
            entries.push(InstallerEntry {
                install_location: loc,
                display_name: pkg_label.clone(),
                display_version: None,
                publisher: None,
                key_name: pkg_label,
                uninstall_string: None,
                is_msi: false,
                is_machine_wide: true,
                managed_by: Some(WindowsPackageSource::Chocolatey { packages }),
            });
        }

        entries
    }

    fn get_val_ci<'a>(map: &'a BTreeMap<String, RegValue>, name: &str) -> Option<&'a RegValue> {
        map.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v)
    }

    fn expand_reg_val(v: &RegValue, home: &Path, env: Env) -> Option<String> {
        let trimmed = v.text.trim();
        if trimmed.is_empty() {
            return None;
        }
        if !v.kind.expands_vars() {
            return Some(trimmed.to_owned());
        }
        // `win::registry::read_values` 保留未展开的 `%VAR%` 原文；`REG_EXPAND_SZ` 需先按传入 `env` 与进程环境展开。
        let lookup = |name: &str| -> Option<String> {
            env(name)
                .or_else(|| env(&name.to_ascii_uppercase()))
                .map(|p| p.display().to_string())
                .or_else(|| name.eq_ignore_ascii_case("USERPROFILE").then(|| home.display().to_string()))
                .or_else(|| sys::env(name).and_then(|v| v.into_string().ok()))
        };
        let (expanded, _) = crate::win::vars::expand_percent(trimmed, &lookup);
        let out = expanded.trim();
        (!out.is_empty()).then(|| out.to_owned())
    }

    fn str_val(map: &BTreeMap<String, RegValue>, name: &str, home: &Path, env: Env) -> Option<String> {
        let v = get_val_ci(map, name)?;
        expand_reg_val(v, home, env)
    }

    fn dword_is_one(map: &BTreeMap<String, RegValue>, name: &str) -> bool {
        let Some(v) = get_val_ci(map, name) else { return false };
        if let Some(bytes) = v.raw_bytes.as_deref()
            && bytes.len() == 4
        {
            return u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) == 1;
        }
        let t = v.text.trim();
        t == "1" || t.eq_ignore_ascii_case("0x1") || t.eq_ignore_ascii_case("0x00000001")
    }

    fn clean_install_path(raw: &str) -> Option<PathBuf> {
        let unquoted = raw.trim().trim_matches('"').trim();
        if unquoted.is_empty() {
            return None;
        }
        let p = Path::new(unquoted);
        if !p.is_absolute() {
            return None;
        }
        if p.exists() {
            Some(sys::real_path(p))
        } else {
            let norm = unquoted.replace('/', r"\");
            let trimmed = if norm.len() > 3 { norm.trim_end_matches('\\') } else { norm.as_str() };
            Some(PathBuf::from(trimmed))
        }
    }

    fn norm_key(p: &Path) -> String {
        p.display().to_string().replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
    }

    fn has_silent_flag(cmd: &str) -> bool {
        let low = cmd.to_ascii_lowercase();
        ["/quiet", "/qn", "--silent", "--yes", "/verysilent"].iter().any(|f| low.contains(f))
            || cmd.split_whitespace().any(|tok| tok == "/S" || tok == "/s")
    }

    #[derive(Clone)]
    struct NodeVendorRecord {
        install_path: PathBuf,
        version: Option<String>,
        is_wow6432: bool,
    }

    fn read_node_vendor_keys(reg_root: &RegRoot, home: &Path, env: Env) -> Vec<NodeVendorRecord> {
        let mut out = Vec::new();
        for (sub, is_wow) in [
            (r"Software\Node.js", false),
            (r"Software\WOW6432Node\Node.js", true),
            (r"Software\WOW6432Node\Software\Node.js", true),
        ] {
            let Ok(vals) = win_imp::reg_read_values(reg_root, RegHive::Hklm, sub) else { continue };
            if let Some(loc) = str_val(&vals, "InstallPath", home, env).and_then(|s| clean_install_path(&s)) {
                out.push(NodeVendorRecord {
                    install_path: loc,
                    version: str_val(&vals, "Version", home, env),
                    is_wow6432: is_wow,
                });
            }
        }
        out
    }

    fn is_node_arp(display_name: &str) -> bool {
        let low = display_name.trim().to_ascii_lowercase();
        low == "node.js" || low.starts_with("node.js ")
    }

    fn match_node_fallback(records: &[NodeVendorRecord], arp_ver: Option<&str>, is_wow6432: bool) -> Option<PathBuf> {
        if let Some(v) = arp_ver {
            if let Some(r) = records.iter().find(|r| {
                r.is_wow6432 == is_wow6432 && r.version.as_deref().is_some_and(|rv| rv.eq_ignore_ascii_case(v))
            }) {
                return Some(r.install_path.clone());
            }
            if let Some(r) = records.iter().find(|r| r.version.as_deref().is_some_and(|rv| rv.eq_ignore_ascii_case(v)))
            {
                return Some(r.install_path.clone());
            }
        }
        records.iter().find(|r| r.is_wow6432 == is_wow6432 && r.version.is_none()).map(|r| r.install_path.clone())
    }

    fn read_go_vendor_key(reg_root: &RegRoot, home: &Path, env: Env) -> Option<PathBuf> {
        for hive in [RegHive::Hkcu, RegHive::Hklm] {
            if let Ok(Some(val)) =
                win_imp::reg_read_value(reg_root, hive, r"Software\GoProgrammingLanguage", "installLocation")
                && let Some(expanded) = expand_reg_val(&val, home, env)
                && let Some(p) = clean_install_path(&expanded)
            {
                return Some(p);
            }
        }
        None
    }

    struct JavaVendorRecord {
        vendor: &'static str,
        version: String,
        install_path: PathBuf,
    }

    fn read_java_vendor_keys(reg_root: &RegRoot, home: &Path, env: Env) -> Vec<JavaVendorRecord> {
        let mut out = Vec::new();
        for hive in [RegHive::Hklm, RegHive::Hkcu] {
            for (vendor, base) in [
                ("adoptium", r"Software\Eclipse Adoptium\JDK"),
                ("adoptium", r"Software\Eclipse Adoptium\JRE"),
                ("adoptium", r"Software\Eclipse Foundation\JDK"),
                ("adoptium", r"Software\AdoptOpenJDK\JDK"),
                ("microsoft", r"Software\Microsoft\JDK"),
            ] {
                for ver in win_imp::reg_list_subkeys(reg_root, hive, base).unwrap_or_default() {
                    let msi_sub = format!(r"{base}\{ver}\hotspot\MSI");
                    if let Ok(Some(val)) = win_imp::reg_read_value(reg_root, hive, &msi_sub, "Path")
                        && let Some(expanded) = expand_reg_val(&val, home, env)
                        && let Some(loc) = clean_install_path(&expanded)
                    {
                        out.push(JavaVendorRecord { vendor, version: ver, install_path: loc });
                    }
                }
            }
            for base in [
                r"Software\JavaSoft\JDK",
                r"Software\JavaSoft\JRE",
                r"Software\JavaSoft\Java Development Kit",
                r"Software\JavaSoft\Java Runtime Environment",
                r"Software\WOW6432Node\JavaSoft\Java Development Kit",
                r"Software\WOW6432Node\JavaSoft\Java Runtime Environment",
            ] {
                for ver in win_imp::reg_list_subkeys(reg_root, hive, base).unwrap_or_default() {
                    let ver_sub = format!(r"{base}\{ver}");
                    let loc = win_imp::reg_read_value(reg_root, hive, &ver_sub, "JavaHome")
                        .ok()
                        .flatten()
                        .and_then(|v| expand_reg_val(&v, home, env))
                        .and_then(|s| clean_install_path(&s))
                        .or_else(|| {
                            win_imp::reg_read_value(reg_root, hive, &format!(r"{ver_sub}\MSI"), "INSTALLDIR")
                                .ok()
                                .flatten()
                                .and_then(|v| expand_reg_val(&v, home, env))
                                .and_then(|s| clean_install_path(&s))
                        });
                    if let Some(loc) = loc {
                        out.push(JavaVendorRecord { vendor: "oracle", version: ver, install_path: loc });
                    }
                }
            }
        }
        out
    }

    fn match_java_fallback(
        records: &[JavaVendorRecord],
        display_name: &str,
        publisher: Option<&str>,
        arp_ver: &str,
    ) -> Option<PathBuf> {
        let low_name = display_name.to_ascii_lowercase();
        let low_pub = publisher.unwrap_or_default().to_ascii_lowercase();
        let want_vendor = if low_name.contains("temurin")
            || low_name.contains("adopt")
            || low_pub.contains("adopt")
            || low_pub.contains("eclipse")
        {
            "adoptium"
        } else if low_name.contains("microsoft") || low_pub.contains("microsoft") {
            "microsoft"
        } else if low_name.contains("java") || low_pub.contains("oracle") {
            "oracle"
        } else {
            return None;
        };
        records
            .iter()
            .find(|r| {
                r.vendor == want_vendor
                    && (r.version.eq_ignore_ascii_case(arp_ver)
                        || r.version.starts_with(arp_ver)
                        || arp_ver.starts_with(&r.version))
            })
            .map(|r| r.install_path.clone())
    }

    struct Pep514Record {
        is_machine_wide: bool,
        company: String,
        tag: String,
        install_location: PathBuf,
        version: Option<String>,
        exe_feature_version: Option<String>,
        display_name: Option<String>,
        managed_by_pymanager: bool,
    }

    fn read_pep514_records(reg_root: &RegRoot, home: &Path, env: Env) -> Vec<Pep514Record> {
        let mut out = Vec::new();
        for &(hive, pep_base) in PYTHON_PEP514_SUBKEYS {
            let is_machine_wide = hive == RegHive::Hklm;
            for company in win_imp::reg_list_subkeys(reg_root, hive, pep_base).unwrap_or_default() {
                let comp_sub = format!(r"{pep_base}\{company}");
                for tag in win_imp::reg_list_subkeys(reg_root, hive, &comp_sub).unwrap_or_default() {
                    let tag_sub = format!(r"{comp_sub}\{tag}");
                    let tag_vals = win_imp::reg_read_values(reg_root, hive, &tag_sub).unwrap_or_default();
                    let ip_vals = win_imp::reg_read_values(reg_root, hive, &format!(r"{tag_sub}\InstallPath"))
                        .unwrap_or_default();
                    let loc = str_val(&ip_vals, "", home, env)
                        .or_else(|| str_val(&ip_vals, "(Default)", home, env))
                        .and_then(|s| clean_install_path(&s))
                        .or_else(|| {
                            str_val(&ip_vals, "ExecutablePath", home, env)
                                .and_then(|exe| Path::new(&exe).parent().map(Path::to_owned))
                                .and_then(|d| clean_install_path(&d.display().to_string()))
                        });
                    let Some(install_location) = loc else { continue };
                    let feat_vals = win_imp::reg_read_values(reg_root, hive, &format!(r"{tag_sub}\InstalledFeatures"))
                        .unwrap_or_default();
                    out.push(Pep514Record {
                        is_machine_wide,
                        company: company.clone(),
                        tag: tag.clone(),
                        install_location,
                        version: str_val(&tag_vals, "Version", home, env)
                            .or_else(|| str_val(&tag_vals, "SysVersion", home, env)),
                        exe_feature_version: str_val(&feat_vals, "exe", home, env),
                        display_name: str_val(&tag_vals, "DisplayName", home, env),
                        managed_by_pymanager: dword_is_one(&tag_vals, "ManagedByPyManager"),
                    });
                }
            }
        }
        out
    }

    fn is_python_burn_arp(display_name: &str, publisher: Option<&str>, bundle_provider: Option<&str>) -> bool {
        if bundle_provider.is_some_and(|b| b.to_ascii_lowercase().starts_with("cpython-")) {
            return true;
        }
        let low_name = display_name.to_ascii_lowercase();
        if !low_name.starts_with("python ") || low_name.contains("launcher") || low_name.contains("manager") {
            return false;
        }
        publisher.is_some_and(|p| p.to_ascii_lowercase().contains("python software foundation"))
    }

    fn match_python_burn_pep514(
        pep514: &[Pep514Record],
        is_machine_wide: bool,
        bundle_provider: Option<&str>,
        arp_display_ver: Option<&str>,
        arp_display_name: &str,
    ) -> Option<PathBuf> {
        let candidates: Vec<&Pep514Record> =
            pep514.iter().filter(|r| !r.managed_by_pymanager && r.company.eq_ignore_ascii_case("PythonCore")).collect();

        // 首选：`BundleProviderKey == "CPython-<WinVer>"` 且同为 `HKCU` 或 `HKLM`（机器级 Burn 在 `HKLM\Software\WOW6432Node`，PEP 514 在 `HKLM\Software\Python`）。
        if let Some(bp) = bundle_provider
            && let Some(want_tag) = bp.strip_prefix("CPython-").or_else(|| bp.strip_prefix("cpython-"))
        {
            if let Some(rec) =
                candidates.iter().find(|r| r.is_machine_wide == is_machine_wide && r.tag.eq_ignore_ascii_case(want_tag))
            {
                return Some(rec.install_location.clone());
            }
            if let Some(rec) = candidates.iter().find(|r| r.tag.eq_ignore_ascii_case(want_tag)) {
                return Some(rec.install_location.clone());
            }
        }

        // 次选：`InstalledFeatures\exe == DisplayVersion`（如 `3.12.10150.0`）。
        if let Some(dv) = arp_display_ver
            && let Some(rec) = candidates.iter().find(|r| {
                r.is_machine_wide == is_machine_wide
                    && r.exe_feature_version.as_deref().is_some_and(|ev| ev.eq_ignore_ascii_case(dv))
            })
        {
            return Some(rec.install_location.clone());
        }

        // 兜底：同作用域下 `Version`（如 `3.12.10`）与 `DisplayName`（`Python 3.12.10 ...`）匹配。
        let low_name = arp_display_name.to_ascii_lowercase();
        candidates
            .iter()
            .find(|r| {
                r.is_machine_wide == is_machine_wide
                    && r.version
                        .as_deref()
                        .is_some_and(|v| low_name.starts_with(&format!("python {}", v.to_ascii_lowercase())))
            })
            .map(|r| r.install_location.clone())
    }

    // ===================== Winget `installed.db` 只读加载（动态 `System32\winsqlite3.dll` + 100% 零字节写原目录） =====================

    type SqliteOpenV2Fn = unsafe extern "system" fn(*const u8, *mut *mut c_void, i32, *const u8) -> i32;
    type SqlitePrepareV2Fn =
        unsafe extern "system" fn(*mut c_void, *const u8, i32, *mut *mut c_void, *mut *const u8) -> i32;
    type SqliteStepFn = unsafe extern "system" fn(*mut c_void) -> i32;
    type SqliteColTextFn = unsafe extern "system" fn(*mut c_void, i32) -> *const u8;
    type SqliteColBytesFn = unsafe extern "system" fn(*mut c_void, i32) -> i32;
    type SqliteFinalizeFn = unsafe extern "system" fn(*mut c_void) -> i32;
    type SqliteCloseFn = unsafe extern "system" fn(*mut c_void) -> i32;

    struct WinSqlite {
        open_v2: SqliteOpenV2Fn,
        prepare_v2: SqlitePrepareV2Fn,
        step: SqliteStepFn,
        column_text: SqliteColTextFn,
        column_bytes: SqliteColBytesFn,
        finalize: SqliteFinalizeFn,
        close: SqliteCloseFn,
    }

    // 函数指针来自进程生存期内常驻的 `System32\winsqlite3.dll`，线程安全。
    unsafe impl Send for WinSqlite {}
    unsafe impl Sync for WinSqlite {}

    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    const SQLITE_OK: i32 = 0;
    const SQLITE_ROW: i32 = 100;
    const SQLITE_OPEN_READONLY: i32 = 0x0000_0001;
    const SQLITE_OPEN_NOMUTEX: i32 = 0x0000_8000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(lpLibFileName: *const u16, hFile: *mut c_void, dwFlags: u32) -> *mut c_void;
        fn GetProcAddress(hModule: *mut c_void, lpProcName: *const u8) -> *mut c_void;
    }

    fn load_winsqlite() -> Option<&'static WinSqlite> {
        static API: OnceLock<Option<WinSqlite>> = OnceLock::new();
        API.get_or_init(|| unsafe {
            let dll_wide: Vec<u16> = "winsqlite3.dll\0".encode_utf16().collect();
            let hmod = LoadLibraryExW(dll_wide.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
            if hmod.is_null() {
                return None;
            }
            let sym = |name: &std::ffi::CStr| -> Option<*mut c_void> {
                let p = GetProcAddress(hmod, name.as_ptr().cast::<u8>());
                (!p.is_null()).then_some(p)
            };
            Some(WinSqlite {
                open_v2: std::mem::transmute::<*mut c_void, SqliteOpenV2Fn>(sym(c"sqlite3_open_v2")?),
                prepare_v2: std::mem::transmute::<*mut c_void, SqlitePrepareV2Fn>(sym(c"sqlite3_prepare_v2")?),
                step: std::mem::transmute::<*mut c_void, SqliteStepFn>(sym(c"sqlite3_step")?),
                column_text: std::mem::transmute::<*mut c_void, SqliteColTextFn>(sym(c"sqlite3_column_text")?),
                column_bytes: std::mem::transmute::<*mut c_void, SqliteColBytesFn>(sym(c"sqlite3_column_bytes")?),
                finalize: std::mem::transmute::<*mut c_void, SqliteFinalizeFn>(sym(c"sqlite3_finalize")?),
                close: std::mem::transmute::<*mut c_void, SqliteCloseFn>(
                    sym(c"sqlite3_close_v2").or_else(|| sym(c"sqlite3_close"))?,
                ),
            })
        })
        .as_ref()
    }

    struct TempDirCleanup(PathBuf);
    impl Drop for TempDirCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn load_winget_product_codes(local_appdata: &Path) -> BTreeMap<String, String> {
        let mut dbs = Vec::new();
        // 1. 桌面 MSIX 打包版：`%LocalAppData%\Packages\Microsoft.DesktopAppInstaller_8wekyb3d8bbwe\LocalState\*\installed.db`
        let packaged_state = local_appdata.join(r"Packages\Microsoft.DesktopAppInstaller_8wekyb3d8bbwe\LocalState");
        for sub in fs::read_dir(&packaged_state).into_iter().flatten().flatten() {
            let db = sub.path().join("installed.db");
            if db.is_file() {
                dbs.push(db);
            }
        }
        // 2. Server / 非打包版：`%LocalAppData%\Microsoft\WinGet\State\*\*\installed.db`（兼顾单层 `State\*\installed.db`）
        let unpacked_state = local_appdata.join(r"Microsoft\WinGet\State");
        for s1 in fs::read_dir(&unpacked_state).into_iter().flatten().flatten() {
            let p1 = s1.path();
            let direct = p1.join("installed.db");
            if direct.is_file() {
                dbs.push(direct);
            }
            for s2 in fs::read_dir(&p1).into_iter().flatten().flatten() {
                let db = s2.path().join("installed.db");
                if db.is_file() {
                    dbs.push(db);
                }
            }
        }

        let mut map = BTreeMap::new();
        for db in dbs {
            query_single_winget_db(&db, &mut map);
        }
        map
    }

    /// 先将 `installed.db` 纯只读读入内存并写到 `sys::temp_dir("run")` 私有副本，再交由 `winsqlite3.dll` 只读查询，
    /// 从物理上杜绝在用户 `Packages\...` 或 `WinGet\State\...` 目录下产生任何 `-wal` / `-shm` / `-journal` 文件。
    fn query_single_winget_db(db_path: &Path, out: &mut BTreeMap<String, String>) {
        let Some(bytes) = sys::read_file(db_path) else { return };
        if !bytes.starts_with(b"SQLite format 3\0") {
            return;
        }
        let Some(api) = load_winsqlite() else { return };

        let tmp_dir = sys::temp_dir("run");
        let _guard = TempDirCleanup(tmp_dir.clone());
        let tmp_db = tmp_dir.join("installed.db");
        if fs::write(&tmp_db, &bytes).is_err() {
            return;
        }
        let Some(tmp_str) = tmp_db.to_str() else { return };
        if tmp_str.as_bytes().contains(&0) {
            return;
        }
        let mut c_path = Vec::with_capacity(tmp_str.len() + 1);
        c_path.extend_from_slice(tmp_str.as_bytes());
        c_path.push(0);

        unsafe {
            let mut db: *mut c_void = ptr::null_mut();
            if (api.open_v2)(c_path.as_ptr(), &mut db, SQLITE_OPEN_READONLY | SQLITE_OPEN_NOMUTEX, ptr::null())
                != SQLITE_OK
                || db.is_null()
            {
                if !db.is_null() {
                    (api.close)(db);
                }
                return;
            }

            const FULL_SQL: &[u8] = b"SELECT lower(p.productcode), COALESCE(i.id, '') \
                FROM productcodes p \
                LEFT JOIN productcodes_map pm ON pm.productcode = p.rowid \
                LEFT JOIN manifest m ON m.rowid = pm.manifest \
                LEFT JOIN ids i ON i.rowid = m.id;\0";
            const FALLBACK_SQL: &[u8] = b"SELECT lower(productcode), '' FROM productcodes;\0";

            let mut stmt: *mut c_void = ptr::null_mut();
            let mut rc = (api.prepare_v2)(db, FULL_SQL.as_ptr(), -1, &mut stmt, ptr::null_mut());
            if rc != SQLITE_OK || stmt.is_null() {
                if !stmt.is_null() {
                    (api.finalize)(stmt);
                    stmt = ptr::null_mut();
                }
                rc = (api.prepare_v2)(db, FALLBACK_SQL.as_ptr(), -1, &mut stmt, ptr::null_mut());
            }

            if rc == SQLITE_OK && !stmt.is_null() {
                while (api.step)(stmt) == SQLITE_ROW {
                    let code = read_col_str(api, stmt, 0);
                    let id = read_col_str(api, stmt, 1);
                    if !code.is_empty() {
                        out.entry(code).or_insert(id);
                    }
                }
                (api.finalize)(stmt);
            }
            (api.close)(db);
        }
    }

    unsafe fn read_col_str(api: &WinSqlite, stmt: *mut c_void, col: i32) -> String {
        unsafe {
            let ptr = (api.column_text)(stmt, col);
            let len = (api.column_bytes)(stmt, col);
            if ptr.is_null() || len <= 0 {
                return String::new();
            }
            let slice = std::slice::from_raw_parts(ptr, len as usize);
            String::from_utf8_lossy(slice).trim().to_owned()
        }
    }

    // ===================== Chocolatey `.nuspec` + `.chocolatey\*\.registry` XML + `lib\*\*.txt` 只读解析 =====================

    #[derive(Default)]
    struct ChocoLedger {
        /// 小写 ARP 子键名 -> 卸载包列表（含依赖它的同族空元包，不含 `-x`）
        arp_key_to_pkgs: BTreeMap<String, Vec<String>>,
        /// 归一化安装路径 -> 卸载包列表
        loc_to_pkgs: BTreeMap<String, Vec<String>>,
        /// 无 ARP 外部解压包（如 `openjdk` 的 `lib\openjdk\*.zip.txt`）
        external_zip_installs: Vec<(PathBuf, Vec<String>)>,
    }

    impl ChocoLedger {
        fn match_arp_or_loc(&self, low_arp_key: &str, norm_loc: &str) -> Option<Vec<String>> {
            self.arp_key_to_pkgs
                .get(low_arp_key)
                .or_else(|| (!norm_loc.is_empty()).then(|| self.loc_to_pkgs.get(norm_loc)).flatten())
                .cloned()
        }
    }

    struct ActiveNuspec {
        id: String,
        deps: Vec<String>,
        has_arp_payload: bool,
    }

    fn load_chocolatey_ledger(home: &Path, env: Env) -> ChocoLedger {
        let designated_choco = env("ChocolateyInstall").filter(|p| p.is_absolute());
        let choco_root = designated_choco.clone().unwrap_or_else(|| PathBuf::from(r"C:\ProgramData\chocolatey"));
        if !choco_root.is_dir() || project(&choco_root, home).is_some() {
            return ChocoLedger::default();
        }
        // 默认路径必须经受保护目录 DACL 校验，防止普通用户在可写盘伪造 `chocolatey`。
        if designated_choco.is_none() && !installed(&choco_root) && !guarded(&choco_root) {
            return ChocoLedger::default();
        }

        // 1. 枚举 `lib\<id>\<id>.nuspec` 确认当前活跃已安装的包及其依赖关系。
        let lib_dir = choco_root.join("lib");
        let mut active: BTreeMap<String, ActiveNuspec> = BTreeMap::new();
        for entry in fs::read_dir(&lib_dir).into_iter().flatten().flatten() {
            let pkg_dir = entry.path();
            if !pkg_dir.is_dir() {
                continue;
            }
            let Some(folder_name) = pkg_dir.file_name().and_then(|n| n.to_str()) else { continue };
            let Some(nuspec_path) = find_nuspec_in_dir(&pkg_dir, folder_name) else { continue };
            let Some(xml) = sys::read_text(&nuspec_path) else { continue };
            let id = extract_xml_tag_value(&xml, "id").unwrap_or_else(|| folder_name.to_owned());
            let deps = extract_nuspec_dependencies(&xml);
            active.insert(id.to_ascii_lowercase(), ActiveNuspec { id, deps, has_arp_payload: false });
        }
        if active.is_empty() {
            return ChocoLedger::default();
        }

        // 2. 解析 `.chocolatey\<id>.<ver>\.registry` 明文 UTF-8 XML。
        let dot_choco = choco_root.join(".chocolatey");
        let mut raw_arp_hits: Vec<(String, String)> = Vec::new(); // (low_arp_key, low_pkg_id)
        let mut raw_loc_hits: Vec<(String, String)> = Vec::new(); // (norm_loc, low_pkg_id)

        let active_keys: Vec<String> = active.keys().cloned().collect();
        for entry in fs::read_dir(&dot_choco).into_iter().flatten().flatten() {
            let snap_dir = entry.path();
            let reg_xml_path = snap_dir.join(".registry");
            if !reg_xml_path.is_file() {
                continue;
            }
            let Some(dir_name) = snap_dir.file_name().and_then(|n| n.to_str()) else { continue };
            let Some(low_pkg_id) = match_dot_chocolatey_pkg(dir_name, &active_keys) else { continue };
            let Some(xml) = sys::read_text(&reg_xml_path) else { continue };

            for key_block in split_xml_blocks(&xml, "key") {
                let mut matched_any = false;
                if let Some(kp) = extract_xml_tag_value(key_block, "KeyPath") {
                    let arp_sub =
                        kp.trim().trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().unwrap_or_default();
                    if !arp_sub.is_empty() {
                        raw_arp_hits.push((arp_sub.to_ascii_lowercase(), low_pkg_id.clone()));
                        matched_any = true;
                    }
                }
                if let Some(loc_raw) = extract_xml_tag_value(key_block, "InstallLocation")
                    && let Some(clean_loc) = clean_install_path(&loc_raw)
                {
                    raw_loc_hits.push((norm_key(&clean_loc), low_pkg_id.clone()));
                    matched_any = true;
                }
                if matched_any && let Some(item) = active.get_mut(&low_pkg_id) {
                    item.has_arp_payload = true;
                }
            }
        }

        let mut ledger = ChocoLedger::default();
        for (low_arp, low_pkg) in raw_arp_hits {
            let pkgs = resolve_choco_uninstall_packages(&low_pkg, &active);
            ledger.arp_key_to_pkgs.insert(low_arp, pkgs);
        }
        for (norm_loc, low_pkg) in raw_loc_hits {
            let pkgs = resolve_choco_uninstall_packages(&low_pkg, &active);
            ledger.loc_to_pkgs.insert(norm_loc, pkgs);
        }

        // 3. 解析 `lib\<id>\*.txt`（如 `openjdk` 的 `*.zip.txt` 外部解压文件清单）。
        let norm_choco_root = norm_key(&choco_root);
        for (low_pkg, info) in &active {
            let pkg_dir = lib_dir.join(&info.id);
            for file in fs::read_dir(&pkg_dir).into_iter().flatten().flatten() {
                let p = file.path();
                let is_txt = p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("txt"));
                if !is_txt || !p.is_file() {
                    continue;
                }
                let Some(text) = sys::read_text(&p) else { continue };
                for ext_root in extract_runtime_roots_from_zip_txt(&text, &norm_choco_root) {
                    let norm_ext = norm_key(&ext_root);
                    let pkgs = resolve_choco_uninstall_packages(low_pkg, &active);
                    ledger.loc_to_pkgs.entry(norm_ext).or_insert_with(|| pkgs.clone());
                    ledger.external_zip_installs.push((ext_root, pkgs));
                }
            }
        }

        ledger
    }

    fn find_nuspec_in_dir(pkg_dir: &Path, folder_name: &str) -> Option<PathBuf> {
        let exact = pkg_dir.join(format!("{folder_name}.nuspec"));
        if exact.is_file() {
            return Some(exact);
        }
        let want = format!("{}.nuspec", folder_name.to_ascii_lowercase());
        fs::read_dir(pkg_dir).into_iter().flatten().flatten().map(|e| e.path()).find(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.to_ascii_lowercase() == want) && p.is_file()
        })
    }

    /// `.chocolatey\<pkgId>.<pkgVer>` 中 `<pkgId>` 本身可能含点号（如 `nodejs.install.22.14.0`），必须选最长匹配的活跃包 ID。
    fn match_dot_chocolatey_pkg(dir_name: &str, active_low_ids: &[String]) -> Option<String> {
        let low = dir_name.to_ascii_lowercase();
        let mut best: Option<&String> = None;
        for id in active_low_ids {
            let valid = if low == *id {
                true
            } else if let Some(rest) = low.strip_prefix(id.as_str()).and_then(|r| r.strip_prefix('.')) {
                rest.chars().next().is_some_and(|c| c.is_ascii_digit())
            } else {
                false
            };
            if valid && best.is_none_or(|cur| id.len() > cur.len()) {
                best = Some(id);
            }
        }
        best.cloned()
    }

    /// 找出仅依赖实际载荷包 `payload_low_id` 的同族空元包（如 `python` -> `python3` -> `python312`，`nodejs` -> `nodejs.install`），
    /// 并列排在载荷包前面输出 `choco uninstall python3 python312 -y`，绝不加 `-x`。
    fn resolve_choco_uninstall_packages(payload_low_id: &str, active: &BTreeMap<String, ActiveNuspec>) -> Vec<String> {
        let Some(payload) = active.get(payload_low_id) else {
            return vec![payload_low_id.to_owned()];
        };
        let mut chain_low = vec![payload_low_id.to_owned()];
        // 最多向上追踪 3 层同族空元包（如 `python312` <- `python3` <- `python`）。
        for _ in 0..3 {
            let mut added = false;
            for (cand_low, cand) in active {
                if chain_low.contains(cand_low) || cand.has_arp_payload {
                    continue;
                }
                // 空元包名必须是载荷包名的前缀（如 `python` / `python3` 之于 `python312`，`nodejs` 之于 `nodejs.install`），
                // 避免把仅依赖 `python3` 的无关第三方应用拉进来。
                let same_family = payload_low_id.starts_with(cand_low.as_str());
                let depends_on_chain = cand.deps.iter().any(|d| chain_low.contains(d));
                if same_family && depends_on_chain {
                    chain_low.push(cand_low.clone());
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        // 外层空元包在前、实际载荷包在最后（并按包名长度升序使 `python` 在 `python3` 前）。
        let payload_name = payload.id.clone();
        let mut metas: Vec<String> = chain_low
            .into_iter()
            .filter(|k| k != payload_low_id)
            .filter_map(|k| active.get(&k).map(|a| a.id.clone()))
            .collect();
        metas.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        metas.push(payload_name);
        metas
    }

    fn extract_runtime_roots_from_zip_txt(text: &str, norm_choco_root: &str) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        for line in text.lines().take(4096) {
            let trimmed = line.trim().trim_matches('"');
            if trimmed.is_empty() {
                continue;
            }
            let p = Path::new(trimmed);
            if !p.is_absolute() {
                continue;
            }
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else { continue };
            let rt = match name.to_ascii_lowercase().as_str() {
                "node.exe" => Some(Runtime::Node),
                "python.exe" => Some(Runtime::Python),
                "java.exe" => Some(Runtime::Java),
                "go.exe" => Some(Runtime::Go),
                _ => None,
            };
            let Some(rt) = rt else { continue };
            let Some(root) = rt.root_from_exe(p) else { continue };
            let Some(clean_root) = clean_install_path(&root.display().to_string()) else { continue };
            let nk = norm_key(&clean_root);
            if !nk.starts_with(norm_choco_root) && !out.iter().any(|existing: &PathBuf| norm_key(existing) == nk) {
                out.push(clean_root);
            }
        }
        out
    }

    fn split_xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
        let open_pat = format!("<{tag}");
        let close_pat = format!("</{tag}>");
        let mut out = Vec::new();
        let mut rest = xml;
        while let Some(start) = rest.find(&open_pat) {
            let after_open = &rest[start + open_pat.len()..];
            let valid_tag_boundary = after_open.starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/');
            if !valid_tag_boundary {
                rest = after_open;
                continue;
            }
            if let Some(rel_close) = rest[start..].find(&close_pat) {
                let end = start + rel_close + close_pat.len();
                out.push(&rest[start..end]);
                rest = &rest[end..];
            } else {
                break;
            }
        }
        out
    }

    fn extract_xml_tag_value(xml: &str, tag: &str) -> Option<String> {
        let open_prefix = format!("<{tag}");
        let close_tag = format!("</{tag}>");
        let mut search = xml;
        while let Some(pos) = search.find(&open_prefix) {
            let after = &search[pos + open_prefix.len()..];
            if !after.starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/') {
                search = after;
                continue;
            }
            let gt = after.find('>')?;
            // 自闭合空标签 `<InstallLocation />`
            if after[..gt].trim_end().ends_with('/') {
                return None;
            }
            let content_start = &after[gt + 1..];
            let end = content_start.find(&close_tag)?;
            let raw = content_start[..end].trim();
            let stripped = raw
                .strip_prefix("<![CDATA[")
                .and_then(|s| s.strip_suffix("]]>"))
                .map_or_else(|| unescape_xml(raw), str::to_owned);
            let trimmed = stripped.trim();
            return (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        None
    }

    fn extract_nuspec_dependencies(xml: &str) -> Vec<String> {
        let mut deps = Vec::new();
        let mut rest = xml;
        while let Some(pos) = rest.find("<dependency") {
            let after = &rest[pos + "<dependency".len()..];
            let Some(end) = after.find('>') else { break };
            let attrs = &after[..end];
            if let Some(id) = extract_xml_attr(attrs, "id") {
                let low = id.to_ascii_lowercase();
                if !low.is_empty() && !deps.contains(&low) {
                    deps.push(low);
                }
            }
            rest = &after[end + 1..];
        }
        deps
    }

    fn extract_xml_attr(attrs: &str, attr_name: &str) -> Option<String> {
        let mut rest = attrs;
        while let Some(eq) = rest.find('=') {
            let before = rest[..eq].trim_end();
            let key = before.rsplit(|c: char| c.is_ascii_whitespace()).next().unwrap_or(before);
            let after = rest[eq + 1..].trim_start();
            let quote = after.chars().next()?;
            if (quote == '"' || quote == '\'')
                && let Some(end_q) = after[1..].find(quote)
            {
                let val = &after[1..1 + end_q];
                if key.eq_ignore_ascii_case(attr_name) {
                    return Some(unescape_xml(val).trim().to_owned());
                }
                rest = &after[1 + end_q + 1..];
                continue;
            }
            rest = &rest[eq + 1..];
        }
        None
    }

    fn unescape_xml(s: &str) -> String {
        s.replace("&quot;", "\"").replace("&apos;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
    }
}

/// 跨模块原语桥接：正式构建直接调用 `crate::win::registry` 与 `crate::sys`；
/// `#[cfg(test)]` 下提供只读 Win32 实现，使独立工作树在第一步并行开发合入前即可完整运行所有单测而不触发第 0 步 `todo!`。
#[cfg(windows)]
mod win_imp {
    #[cfg(not(test))]
    use std::{collections::BTreeMap, io, path::PathBuf};
    use std::{ffi::c_void, os::windows::ffi::OsStrExt, path::Path, ptr};

    #[cfg(not(test))]
    use crate::win::registry::{RegHive, RegRoot, RegValue};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(lpLibFileName: *const u16, hFile: *mut c_void, dwFlags: u32) -> *mut c_void;
        fn FreeLibrary(hLibModule: *mut c_void) -> i32;
        fn FindResourceW(hModule: *mut c_void, lpName: *const u16, lpType: *const u16) -> *mut c_void;
        fn SizeofResource(hModule: *mut c_void, hResInfo: *mut c_void) -> u32;
        fn LoadResource(hModule: *mut c_void, hResInfo: *mut c_void) -> *mut c_void;
        fn LockResource(hResData: *mut c_void) -> *mut c_void;
    }

    /// 以纯数据文件方式映射 PE（绝不执行任何入口点或 `DllMain`），读取指定 `RT_RCDATA` 资源的 UTF-8 文本。
    pub fn read_pe_rcdata_utf8(exe: &Path, resource_name: &str) -> Option<String> {
        const LOAD_LIBRARY_AS_DATAFILE: u32 = 0x0000_0002;
        const LOAD_LIBRARY_AS_IMAGE_RESOURCE: u32 = 0x0000_0020;
        const RT_RCDATA: *const u16 = 10usize as *const u16;

        let wide_path: Vec<u16> = exe.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let wide_name: Vec<u16> = resource_name.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let hmod = LoadLibraryExW(
                wide_path.as_ptr(),
                ptr::null_mut(),
                LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
            );
            if hmod.is_null() {
                return None;
            }
            let out = (|| {
                let hres = FindResourceW(hmod, wide_name.as_ptr(), RT_RCDATA);
                if hres.is_null() {
                    return None;
                }
                let size = SizeofResource(hmod, hres) as usize;
                if size == 0 || size > (1 << 20) {
                    return None;
                }
                let hdata = LoadResource(hmod, hres);
                if hdata.is_null() {
                    return None;
                }
                let ptr = LockResource(hdata).cast::<u8>();
                if ptr.is_null() {
                    return None;
                }
                let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
                String::from_utf8(bytes).ok()
            })();
            FreeLibrary(hmod);
            out
        }
    }

    #[cfg(not(test))]
    pub fn reg_read_value(root: &RegRoot, hive: RegHive, subkey: &str, name: &str) -> io::Result<Option<RegValue>> {
        crate::win::registry::read_value(root, hive, subkey, name)
    }

    #[cfg(not(test))]
    pub fn reg_read_values(root: &RegRoot, hive: RegHive, subkey: &str) -> io::Result<BTreeMap<String, RegValue>> {
        crate::win::registry::read_values(root, hive, subkey)
    }

    #[cfg(not(test))]
    pub fn reg_list_subkeys(root: &RegRoot, hive: RegHive, subkey: &str) -> io::Result<Vec<String>> {
        crate::win::registry::list_subkeys(root, hive, subkey)
    }

    #[cfg(not(test))]
    pub fn app_exec_link_target(path: &Path) -> Option<(String, PathBuf)> {
        crate::sys::app_exec_link_target(path)
    }

    #[cfg(not(test))]
    pub fn only_root_writes(dir: &Path) -> bool {
        crate::sys::only_root_writes(dir)
    }

    #[cfg(not(test))]
    pub fn is_of_service(dir: &Path) -> bool {
        crate::sys::is_of_service(dir)
    }

    #[cfg(not(test))]
    pub fn is_elevated() -> bool {
        crate::sys::is_elevated()
    }

    #[cfg(not(test))]
    pub fn other_user(path: &Path, home_only: bool) -> Option<String> {
        crate::sys::other_user(path, home_only)
    }

    // --------------------- 单测期只读 Win32 实现（零写入本机环境） ---------------------
    #[cfg(test)]
    pub use test_win32::*;

    #[cfg(test)]
    mod test_win32 {
        use std::{
            collections::BTreeMap,
            ffi::c_void,
            io,
            os::windows::ffi::OsStrExt,
            path::{Path, PathBuf},
            ptr,
        };

        use crate::win::registry::{RegHive, RegRoot, RegType, RegValue};

        type Hkey = isize;
        const HKEY_CURRENT_USER: Hkey = 0x8000_0001u32 as i32 as isize;
        const HKEY_LOCAL_MACHINE: Hkey = 0x8000_0002u32 as i32 as isize;
        const KEY_READ: u32 = 0x0002_0019;
        const ERROR_SUCCESS: i32 = 0;
        const ERROR_FILE_NOT_FOUND: i32 = 2;
        const ERROR_PATH_NOT_FOUND: i32 = 3;
        const ERROR_MORE_DATA: i32 = 234;
        const ERROR_NO_MORE_ITEMS: i32 = 259;

        // FFI 签名与 `win/registry.rs`、`sys/windows/fs.rs`、`sys/windows/host.rs` 保持 100% 一致，杜绝合入后 `clashing_extern_declarations`。
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn RegOpenKeyExW(
                hkey: Hkey,
                sub_key: *const u16,
                options: u32,
                sam_desired: u32,
                phk_result: *mut Hkey,
            ) -> i32;
            fn RegCloseKey(hkey: Hkey) -> i32;
            fn RegQueryValueExW(
                hkey: Hkey,
                value_name: *const u16,
                reserved: *mut u32,
                lp_type: *mut u32,
                lp_data: *mut u8,
                lpcb_data: *mut u32,
            ) -> i32;
            fn RegEnumKeyExW(
                hkey: Hkey,
                dw_index: u32,
                lp_name: *mut u16,
                lpcch_name: *mut u32,
                lp_reserved: *mut u32,
                lp_class: *mut u16,
                lpcch_class: *mut u32,
                lpft_last_write_time: *mut [u32; 2],
            ) -> i32;
            fn RegEnumValueW(
                hkey: Hkey,
                dw_index: u32,
                lp_value_name: *mut u16,
                lpcch_value_name: *mut u32,
                lp_reserved: *mut u32,
                lp_type: *mut u32,
                lp_data: *mut u8,
                lpcb_data: *mut u32,
            ) -> i32;
            fn GetSecurityInfo(
                handle: *mut c_void,
                obj_type: u32,
                info: u32,
                owner: *mut *mut c_void,
                group: *mut *mut c_void,
                dacl: *mut *mut c_void,
                sacl: *mut *mut c_void,
                sd: *mut *mut c_void,
            ) -> u32;
            fn GetAce(acl: *const c_void, index: u32, ace: *mut *mut c_void) -> i32;
            fn EqualSid(sid1: *mut c_void, sid2: *mut c_void) -> i32;
            fn CreateWellKnownSid(
                well_known_sid_type: u32,
                domain_sid: *mut c_void,
                p_sid: *mut c_void,
                cb_sid: *mut u32,
            ) -> i32;
            fn ConvertStringSidToSidW(string_sid: *const u16, sid: *mut *mut c_void) -> i32;
            fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
            fn GetTokenInformation(
                token: *mut c_void,
                class: u32,
                info: *mut c_void,
                len: u32,
                ret_len: *mut u32,
            ) -> i32;
        }

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateFileW(
                lpFileName: *const u16,
                dwDesiredAccess: u32,
                dwShareMode: u32,
                lpSecurityAttributes: *const c_void,
                dwCreationDisposition: u32,
                dwFlagsAndAttributes: u32,
                hTemplateFile: *mut c_void,
            ) -> *mut c_void;
            fn DeviceIoControl(
                hDevice: *mut c_void,
                dwIoControlCode: u32,
                lpInBuffer: *const c_void,
                nInBufferSize: u32,
                lpOutBuffer: *mut c_void,
                nOutBufferSize: u32,
                lpBytesReturned: *mut u32,
                lpOverlapped: *mut c_void,
            ) -> i32;
            fn CloseHandle(hObject: *mut c_void) -> i32;
            fn LocalFree(hMem: *mut c_void) -> *mut c_void;
            fn GetCurrentProcess() -> *mut c_void;
        }

        fn hive_handle(hive: RegHive) -> Hkey {
            match hive {
                RegHive::Hklm => HKEY_LOCAL_MACHINE,
                RegHive::Hkcu => HKEY_CURRENT_USER,
            }
        }

        fn to_wide(s: &str) -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        }

        struct KeyGuard(Hkey);
        impl Drop for KeyGuard {
            fn drop(&mut self) {
                unsafe {
                    RegCloseKey(self.0);
                }
            }
        }

        fn decode_reg_value(raw_type: u32, bytes: Vec<u8>) -> RegValue {
            let kind = RegType::from_raw(raw_type);
            match kind {
                RegType::Sz | RegType::ExpandSz => {
                    let mut u16s: Vec<u16> = bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
                    while u16s.last() == Some(&0) {
                        u16s.pop();
                    }
                    let text = String::from_utf16_lossy(&u16s);
                    RegValue { kind, text, raw_bytes: None }
                }
                RegType::Other(4) if bytes.len() == 4 => {
                    let n = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                    RegValue { kind, text: n.to_string(), raw_bytes: Some(bytes) }
                }
                _ => RegValue { kind, text: String::new(), raw_bytes: Some(bytes) },
            }
        }

        pub fn reg_read_value(root: &RegRoot, hive: RegHive, subkey: &str, name: &str) -> io::Result<Option<RegValue>> {
            let (real_hive, real_sub) = root.resolve(hive, subkey)?;
            let wsub = to_wide(&real_sub);
            let wname = to_wide(name);
            unsafe {
                let mut hkey: Hkey = 0;
                let rc = RegOpenKeyExW(hive_handle(real_hive), wsub.as_ptr(), 0, KEY_READ, &mut hkey);
                if matches!(rc, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
                    return Ok(None);
                }
                if rc != ERROR_SUCCESS {
                    return Err(io::Error::from_raw_os_error(rc));
                }
                let _guard = KeyGuard(hkey);
                let mut raw_type: u32 = 0;
                let mut size: u32 = 0;
                let rc =
                    RegQueryValueExW(hkey, wname.as_ptr(), ptr::null_mut(), &mut raw_type, ptr::null_mut(), &mut size);
                if matches!(rc, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
                    return Ok(None);
                }
                if rc != ERROR_SUCCESS && rc != ERROR_MORE_DATA {
                    return Err(io::Error::from_raw_os_error(rc));
                }
                let mut buf = vec![0u8; size as usize];
                loop {
                    let mut len = buf.len() as u32;
                    let rc = RegQueryValueExW(
                        hkey,
                        wname.as_ptr(),
                        ptr::null_mut(),
                        &mut raw_type,
                        if buf.is_empty() { ptr::null_mut() } else { buf.as_mut_ptr() },
                        &mut len,
                    );
                    if rc == ERROR_MORE_DATA {
                        buf.resize(len as usize + 64, 0);
                        continue;
                    }
                    if rc != ERROR_SUCCESS {
                        return Err(io::Error::from_raw_os_error(rc));
                    }
                    buf.truncate(len as usize);
                    return Ok(Some(decode_reg_value(raw_type, buf)));
                }
            }
        }

        pub fn reg_read_values(root: &RegRoot, hive: RegHive, subkey: &str) -> io::Result<BTreeMap<String, RegValue>> {
            let (real_hive, real_sub) = root.resolve(hive, subkey)?;
            let wsub = to_wide(&real_sub);
            unsafe {
                let mut hkey: Hkey = 0;
                let rc = RegOpenKeyExW(hive_handle(real_hive), wsub.as_ptr(), 0, KEY_READ, &mut hkey);
                if matches!(rc, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
                    return Ok(BTreeMap::new());
                }
                if rc != ERROR_SUCCESS {
                    return Err(io::Error::from_raw_os_error(rc));
                }
                let _guard = KeyGuard(hkey);
                let mut map = BTreeMap::new();
                let mut idx: u32 = 0;
                loop {
                    let mut name_buf = vec![0u16; 512];
                    let mut data_buf = vec![0u8; 2048];
                    loop {
                        let mut name_len = name_buf.len() as u32;
                        let mut data_len = data_buf.len() as u32;
                        let mut raw_type: u32 = 0;
                        let rc = RegEnumValueW(
                            hkey,
                            idx,
                            name_buf.as_mut_ptr(),
                            &mut name_len,
                            ptr::null_mut(),
                            &mut raw_type,
                            data_buf.as_mut_ptr(),
                            &mut data_len,
                        );
                        if rc == ERROR_NO_MORE_ITEMS {
                            return Ok(map);
                        }
                        if rc == ERROR_MORE_DATA {
                            if name_len as usize >= name_buf.len() {
                                name_buf.resize(name_buf.len() * 2, 0);
                            }
                            if data_len as usize > data_buf.len() {
                                data_buf.resize(data_len as usize + 128, 0);
                            } else {
                                name_buf.resize(name_buf.len() * 2, 0);
                                data_buf.resize(data_buf.len() * 2, 0);
                            }
                            continue;
                        }
                        if rc != ERROR_SUCCESS {
                            return Err(io::Error::from_raw_os_error(rc));
                        }
                        let val_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
                        let mut bytes = data_buf;
                        bytes.truncate(data_len as usize);
                        map.insert(val_name, decode_reg_value(raw_type, bytes));
                        break;
                    }
                    idx += 1;
                }
            }
        }

        pub fn reg_list_subkeys(root: &RegRoot, hive: RegHive, subkey: &str) -> io::Result<Vec<String>> {
            let (real_hive, real_sub) = root.resolve(hive, subkey)?;
            let wsub = to_wide(&real_sub);
            unsafe {
                let mut hkey: Hkey = 0;
                let rc = RegOpenKeyExW(hive_handle(real_hive), wsub.as_ptr(), 0, KEY_READ, &mut hkey);
                if matches!(rc, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
                    return Ok(Vec::new());
                }
                if rc != ERROR_SUCCESS {
                    return Err(io::Error::from_raw_os_error(rc));
                }
                let _guard = KeyGuard(hkey);
                let mut out = Vec::new();
                let mut idx: u32 = 0;
                let mut buf = vec![0u16; 512];
                loop {
                    let mut len = buf.len() as u32;
                    let rc = RegEnumKeyExW(
                        hkey,
                        idx,
                        buf.as_mut_ptr(),
                        &mut len,
                        ptr::null_mut(),
                        ptr::null_mut(),
                        ptr::null_mut(),
                        ptr::null_mut(),
                    );
                    if rc == ERROR_NO_MORE_ITEMS {
                        break;
                    }
                    if rc == ERROR_MORE_DATA {
                        buf.resize(buf.len() * 2, 0);
                        continue;
                    }
                    if rc != ERROR_SUCCESS {
                        return Err(io::Error::from_raw_os_error(rc));
                    }
                    out.push(String::from_utf16_lossy(&buf[..len as usize]));
                    idx += 1;
                }
                Ok(out)
            }
        }

        pub fn app_exec_link_target(path: &Path) -> Option<(String, PathBuf)> {
            const OPEN_EXISTING: u32 = 3;
            const FILE_SHARE_ALL: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            const FSCTL_GET_REPARSE_POINT: u32 = 0x0009_00A8;
            const IO_REPARSE_TAG_APPEXECLINK: u32 = 0x8000_001B;
            const INVALID_HANDLE: isize = -1;

            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            unsafe {
                let h = CreateFileW(
                    wide.as_ptr(),
                    0,
                    FILE_SHARE_ALL,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    ptr::null_mut(),
                );
                if h.is_null() || h as isize == INVALID_HANDLE {
                    return None;
                }
                let mut buf = vec![0u8; 16 * 1024];
                let mut returned: u32 = 0;
                let ok = DeviceIoControl(
                    h,
                    FSCTL_GET_REPARSE_POINT,
                    ptr::null(),
                    0,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut returned,
                    ptr::null_mut(),
                );
                CloseHandle(h);
                if ok == 0 || (returned as usize) < 12 {
                    return None;
                }
                let tag = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
                if tag != IO_REPARSE_TAG_APPEXECLINK {
                    return None;
                }
                // REPARSE_DATA_BUFFER 头部 8 字节，接着 4 字节 Version（Version == 3），随后是 4 个 NUL 结尾 UTF-16LE 字符串。
                let payload = &buf[12..returned as usize];
                let u16s: Vec<u16> = payload.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
                let mut strings = u16s.split(|&ch| ch == 0).map(String::from_utf16_lossy);
                let _pkg_id = strings.next()?;
                let aumid = strings.next()?;
                let target_exe = strings.next()?;
                (!aumid.is_empty() && !target_exe.is_empty()).then(|| (aumid, PathBuf::from(target_exe)))
            }
        }

        #[repr(C)]
        struct Acl {
            acl_revision: u8,
            sbz1: u8,
            acl_size: u16,
            ace_count: u16,
            sbz2: u16,
        }

        #[repr(C)]
        struct AceHeader {
            ace_type: u8,
            ace_flags: u8,
            ace_size: u16,
        }

        #[repr(C)]
        struct AccessAllowedAce {
            header: AceHeader,
            mask: u32,
            sid_start: u32,
        }

        pub fn only_root_writes(dir: &Path) -> bool {
            const READ_CONTROL: u32 = 0x0002_0000;
            const FILE_SHARE_ALL: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;
            const OPEN_EXISTING: u32 = 3;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            const INVALID_HANDLE: isize = -1;
            const SE_FILE_OBJECT: u32 = 1;
            const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
            const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
            const INHERIT_ONLY_ACE: u8 = 0x08;
            const WRITE_MASK: u32 = 0x0002
                | 0x0004
                | 0x0010
                | 0x0040
                | 0x0100
                | 0x0001_0000
                | 0x0004_0000
                | 0x0008_0000
                | 0x4000_0000
                | 0x1000_0000;
            const WIN_LOCAL_SYSTEM_SID: u32 = 22;
            const WIN_BUILTIN_ADMINISTRATORS_SID: u32 = 26;

            let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            unsafe {
                let h = CreateFileW(
                    wide.as_ptr(),
                    READ_CONTROL,
                    FILE_SHARE_ALL,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    ptr::null_mut(),
                );
                if h.is_null() || h as isize == INVALID_HANDLE {
                    return false;
                }
                struct HandleGuard(*mut c_void);
                impl Drop for HandleGuard {
                    fn drop(&mut self) {
                        unsafe {
                            let _ = CloseHandle(self.0);
                        }
                    }
                }
                let _h_guard = HandleGuard(h);

                let mut dacl: *mut c_void = ptr::null_mut();
                let mut sd: *mut c_void = ptr::null_mut();
                let rc = GetSecurityInfo(
                    h,
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut dacl,
                    ptr::null_mut(),
                    &mut sd,
                );
                if rc != 0 {
                    return false;
                }
                struct SdGuard(*mut c_void);
                impl Drop for SdGuard {
                    fn drop(&mut self) {
                        if !self.0.is_null() {
                            unsafe {
                                LocalFree(self.0);
                            }
                        }
                    }
                }
                let _sd_guard = SdGuard(sd);
                if dacl.is_null() {
                    // NULL DACL 允许所有人完全控制，绝非管理员独占目录。
                    return false;
                }

                let mut sys_sid = [0u8; 68];
                let mut sys_len = sys_sid.len() as u32;
                let has_sys = CreateWellKnownSid(
                    WIN_LOCAL_SYSTEM_SID,
                    ptr::null_mut(),
                    sys_sid.as_mut_ptr().cast(),
                    &mut sys_len,
                ) != 0;
                let mut adm_sid = [0u8; 68];
                let mut adm_len = adm_sid.len() as u32;
                let has_adm = CreateWellKnownSid(
                    WIN_BUILTIN_ADMINISTRATORS_SID,
                    ptr::null_mut(),
                    adm_sid.as_mut_ptr().cast(),
                    &mut adm_len,
                ) != 0;
                let ti_str = to_wide("S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464");
                let mut ti_sid: *mut c_void = ptr::null_mut();
                let _ = ConvertStringSidToSidW(ti_str.as_ptr(), &mut ti_sid);
                let _ti_guard = SdGuard(ti_sid);

                let count = (*dacl.cast::<Acl>()).ace_count as u32;
                for i in 0..count {
                    let mut ace_ptr: *mut c_void = ptr::null_mut();
                    if GetAce(dacl.cast_const(), i, &mut ace_ptr) == 0 || ace_ptr.is_null() {
                        return false;
                    }
                    let hdr = &*(ace_ptr.cast::<AceHeader>());
                    // `INHERIT_ONLY_ACE`（如 `C:\Program Files` 上的 `CREATOR OWNER:(OI)(CI)(IO)(F)`）不作用于当前目录自身。
                    if hdr.ace_type != ACCESS_ALLOWED_ACE_TYPE || (hdr.ace_flags & INHERIT_ONLY_ACE) != 0 {
                        continue;
                    }
                    let allow = &*(ace_ptr.cast::<AccessAllowedAce>());
                    if (allow.mask & WRITE_MASK) == 0 {
                        continue;
                    }
                    let sid = (&raw const allow.sid_start) as *mut c_void;
                    let is_priv = (has_sys && EqualSid(sid, sys_sid.as_mut_ptr().cast()) != 0)
                        || (has_adm && EqualSid(sid, adm_sid.as_mut_ptr().cast()) != 0)
                        || (!ti_sid.is_null() && EqualSid(sid, ti_sid) != 0);
                    if !is_priv {
                        return false;
                    }
                }
                true
            }
        }

        pub fn is_of_service(dir: &Path) -> bool {
            let norm = dir.display().to_string().replace('\\', "/").to_ascii_lowercase();
            norm.get(2..).is_some_and(|after| after == "/inetpub" || after.starts_with("/inetpub/"))
        }

        pub fn is_elevated() -> bool {
            const TOKEN_QUERY: u32 = 0x0008;
            const TOKEN_ELEVATION: u32 = 20;
            unsafe {
                let mut tok: *mut c_void = ptr::null_mut();
                if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
                    return false;
                }
                let mut elev: u32 = 0;
                let mut ret: u32 = 0;
                let ok = GetTokenInformation(tok, TOKEN_ELEVATION, (&raw mut elev).cast(), 4, &mut ret);
                CloseHandle(tok);
                ok != 0 && elev != 0
            }
        }

        pub fn other_user(path: &Path, _home_only: bool) -> Option<String> {
            let norm = path.display().to_string().replace('\\', "/");
            if norm.as_bytes().get(1) != Some(&b':') {
                return None;
            }
            let after = norm[2..].trim_start_matches('/');
            if !after.get(..6).is_some_and(|s| s.eq_ignore_ascii_case("users/")) {
                return None;
            }
            let user_seg = after[6..].split('/').next().unwrap_or_default();
            if user_seg.is_empty() {
                return None;
            }
            for shared in ["Public", "Default", "Default User", "All Users"] {
                if user_seg.eq_ignore_ascii_case(shared) {
                    return None;
                }
            }
            let my_name = crate::sys::home_dir()
                .and_then(|h| h.file_name().and_then(|n| n.to_str()).map(str::to_owned))
                .unwrap_or_default();
            (!my_name.is_empty() && !user_seg.eq_ignore_ascii_case(&my_name)).then(|| user_seg.to_owned())
        }
    }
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
        assert_eq!(home_of("fnm", &|_| None, &home), home.join("AppData/Roaming/fnm"));
        assert_eq!(home_of("volta", &|_| None, &home), home.join("AppData/Local/Volta"));
        assert_eq!(home_of("pyenv", &|_| None, &home), home.join(".pyenv/pyenv-win"));

        fs::remove_dir_all(home).unwrap();
    }

    /// 隔离测试注册表（`HKCU\Software\codamend-test\...`）写辅助与自动清理守卫，100% 不碰宿主机真实环境。
    #[cfg(windows)]
    mod win_test_helpers {
        use std::{ffi::c_void, fs, path::Path, ptr};

        use crate::win::registry::{RegHive, RegRoot};

        type Hkey = isize;
        const HKEY_CURRENT_USER: Hkey = 0x8000_0001u32 as i32 as isize;
        const KEY_WRITE: u32 = 0x0002_0006;
        const REG_SZ: u32 = 1;
        const REG_EXPAND_SZ: u32 = 2;
        const REG_DWORD: u32 = 4;

        // 与 `win/registry.rs` 的 `win_tests` 保持 100% 相同 FFI 签名，杜绝合入后 `clashing_extern_declarations`。
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn RegCreateKeyExW(
                hkey: Hkey,
                sub_key: *const u16,
                reserved: u32,
                lp_class: *mut u16,
                dw_options: u32,
                sam_desired: u32,
                lp_security_attributes: *const u8,
                phk_result: *mut Hkey,
                lpdw_disposition: *mut u32,
            ) -> i32;
            fn RegSetValueExW(
                hkey: Hkey,
                lp_value_name: *const u16,
                reserved: u32,
                dw_type: u32,
                lp_data: *const u8,
                cb_data: u32,
            ) -> i32;
            fn RegDeleteTreeW(hkey: Hkey, lp_sub_key: *const u16) -> i32;
            fn RegDeleteKeyW(hkey: Hkey, lp_sub_key: *const u16) -> i32;
            fn RegCloseKey(hkey: Hkey) -> i32;
        }

        fn to_wide(s: &str) -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        }

        pub struct TestRegSandbox {
            pub root: RegRoot,
            prefix: String,
        }

        impl TestRegSandbox {
            pub fn new(case_name: &str) -> Self {
                let prefix = format!(r"Software\codamend-test\dev-owner-{}-{case_name}", std::process::id());
                unsafe {
                    let w = to_wide(&prefix);
                    let _ = RegDeleteTreeW(HKEY_CURRENT_USER, w.as_ptr());
                }
                let root = RegRoot::redirected(&prefix).unwrap();
                Self { root, prefix }
            }

            fn set_str_typed(&self, hive: RegHive, subkey: &str, name: &str, val: &str, reg_type: u32) {
                let (_, real_sub) = self.root.resolve(hive, subkey).unwrap();
                let wsub = to_wide(&real_sub);
                let wname = to_wide(name);
                let wval = to_wide(val);
                unsafe {
                    let mut hkey: Hkey = 0;
                    assert_eq!(
                        RegCreateKeyExW(
                            HKEY_CURRENT_USER,
                            wsub.as_ptr(),
                            0,
                            ptr::null_mut(),
                            0,
                            KEY_WRITE,
                            ptr::null(),
                            &mut hkey,
                            ptr::null_mut(),
                        ),
                        0
                    );
                    let bytes = std::slice::from_raw_parts(wval.as_ptr().cast::<u8>(), wval.len() * 2);
                    assert_eq!(
                        RegSetValueExW(hkey, wname.as_ptr(), 0, reg_type, bytes.as_ptr(), bytes.len() as u32),
                        0
                    );
                    RegCloseKey(hkey);
                }
            }

            pub fn set_sz(&self, hive: RegHive, subkey: &str, name: &str, val: &str) {
                self.set_str_typed(hive, subkey, name, val, REG_SZ);
            }

            pub fn set_expand_sz(&self, hive: RegHive, subkey: &str, name: &str, val: &str) {
                self.set_str_typed(hive, subkey, name, val, REG_EXPAND_SZ);
            }

            pub fn set_dword(&self, hive: RegHive, subkey: &str, name: &str, val: u32) {
                let (_, real_sub) = self.root.resolve(hive, subkey).unwrap();
                let wsub = to_wide(&real_sub);
                let wname = to_wide(name);
                let bytes = val.to_le_bytes();
                unsafe {
                    let mut hkey: Hkey = 0;
                    assert_eq!(
                        RegCreateKeyExW(
                            HKEY_CURRENT_USER,
                            wsub.as_ptr(),
                            0,
                            ptr::null_mut(),
                            0,
                            KEY_WRITE,
                            ptr::null(),
                            &mut hkey,
                            ptr::null_mut(),
                        ),
                        0
                    );
                    assert_eq!(RegSetValueExW(hkey, wname.as_ptr(), 0, REG_DWORD, bytes.as_ptr(), 4), 0);
                    RegCloseKey(hkey);
                }
            }
        }

        impl Drop for TestRegSandbox {
            fn drop(&mut self) {
                unsafe {
                    let w = to_wide(&self.prefix);
                    let _ = RegDeleteTreeW(HKEY_CURRENT_USER, w.as_ptr());
                    let parent = to_wide(r"Software\codamend-test");
                    let _ = RegDeleteKeyW(HKEY_CURRENT_USER, parent.as_ptr());
                }
            }
        }

        /// 用系统 `System32\winsqlite3.dll` 在 `%TEMP%` 测试目录内生成真实 SQLite 3 `installed.db`。
        pub fn write_test_winget_sqlite_db(db_path: &Path, sql: &str) {
            const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
            const SQLITE_OPEN_READWRITE: i32 = 0x0000_0002;
            const SQLITE_OPEN_CREATE: i32 = 0x0000_0004;

            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn LoadLibraryExW(lpLibFileName: *const u16, hFile: *mut c_void, dwFlags: u32) -> *mut c_void;
                fn GetProcAddress(hModule: *mut c_void, lpProcName: *const u8) -> *mut c_void;
            }

            fs::create_dir_all(db_path.parent().unwrap()).unwrap();
            let mut c_path = db_path.to_str().unwrap().as_bytes().to_vec();
            c_path.push(0);
            let mut c_sql = sql.as_bytes().to_vec();
            c_sql.push(0);

            unsafe {
                let wdll = to_wide("winsqlite3.dll");
                let hmod = LoadLibraryExW(wdll.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
                assert!(!hmod.is_null(), "System32\\winsqlite3.dll 应当可用");
                type OpenFn = unsafe extern "system" fn(*const u8, *mut *mut c_void, i32, *const u8) -> i32;
                type ExecFn =
                    unsafe extern "system" fn(*mut c_void, *const u8, *const c_void, *mut c_void, *mut *mut u8) -> i32;
                type CloseFn = unsafe extern "system" fn(*mut c_void) -> i32;

                let open_v2 = std::mem::transmute::<*mut c_void, OpenFn>(GetProcAddress(
                    hmod,
                    c"sqlite3_open_v2".as_ptr().cast::<u8>(),
                ));
                let exec = std::mem::transmute::<*mut c_void, ExecFn>(GetProcAddress(
                    hmod,
                    c"sqlite3_exec".as_ptr().cast::<u8>(),
                ));
                let close = std::mem::transmute::<*mut c_void, CloseFn>(GetProcAddress(
                    hmod,
                    c"sqlite3_close".as_ptr().cast::<u8>(),
                ));

                let mut db: *mut c_void = ptr::null_mut();
                assert_eq!(
                    open_v2(c_path.as_ptr(), &mut db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, ptr::null()),
                    0
                );
                assert_eq!(exec(db, c_sql.as_ptr(), ptr::null(), ptr::null_mut(), ptr::null_mut()), 0);
                assert_eq!(close(db), 0);
            }
        }

        /// 在 `%TEMP%` 测试目录内创建 NTFS 目录联接（无需管理员权限或开发者模式）。
        pub fn make_test_junction(link: &Path, target: &Path) {
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            let link_win = link.display().to_string().replace('/', r"\");
            let target_win = target.display().to_string().replace('/', r"\");
            let out = std::process::Command::new("cmd.exe")
                .args(["/d", "/c", "mklink", "/J", &link_win, &target_win])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "mklink /J 应当在普通权限下成功: {link_win} -> {target_win}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        /// 先摘除树内所有重解析点（Junction）再删除目录树，避免文件系统过滤驱动下并发删联接与目标报 `ERROR_DIR_NOT_EMPTY (145)`。
        pub fn cleanup_test_tree(root: &Path) {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

            fn unlink_junctions(dir: &Path) {
                let Ok(entries) = fs::read_dir(dir) else { return };
                for entry in entries.flatten() {
                    let p = entry.path();
                    let Ok(meta) = fs::symlink_metadata(&p) else { continue };
                    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                        let _ = fs::remove_dir(&p);
                    } else if meta.is_dir() {
                        unlink_junctions(&p);
                    }
                }
            }

            unlink_junctions(root);
            for attempt in 0..4 {
                match fs::remove_dir_all(root) {
                    Ok(()) => return,
                    Err(_) if !root.exists() => return,
                    Err(_) if attempt < 3 => std::thread::sleep(std::time::Duration::from_millis(25)),
                    Err(e) => panic!("清理测试目录失败 {}: {e}", root.display()),
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn discovers_arp_msi_burn_pymanager_winget_sqlite_and_chocolatey_without_touching_user_dirs() {
        use crate::win::registry::RegHive::{Hkcu, Hklm};
        use Runtime::*;
        use win_test_helpers::{TestRegSandbox, write_test_winget_sqlite_db};

        let sandbox = TestRegSandbox::new("installers");
        let home = sys::real_path(&sys::temp_dir("win-reg-owner"));
        let local_app = home.join("AppData/Local");
        let choco_root = home.join("choco-install");

        let uninst_64 = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
        let uninst_32 = r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall";

        // 1. Node.js 官方 `.msi`：`InstallLocation` 为空，靠 `HKLM\Software\Node.js` + `Version == DisplayVersion` 关联，且 `MsiExec.exe /I` 转为 `/x ... /qn /norestart`
        let node_guid = "{EA4A8E4A-F5BF-454F-B107-666BE3F30608}";
        sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{node_guid}"), "DisplayName", "Node.js");
        sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{node_guid}"), "DisplayVersion", "22.14.0");
        sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{node_guid}"), "InstallLocation", "");
        sandbox.set_sz(
            Hklm,
            &format!(r"{uninst_64}\{node_guid}"),
            "UninstallString",
            &format!("MsiExec.exe /I{node_guid}"),
        );
        sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{node_guid}"), "WindowsInstaller", 1);
        sandbox.set_sz(Hklm, r"Software\Node.js", "InstallPath", r"C:\Program Files\nodejs\");
        sandbox.set_sz(Hklm, r"Software\Node.js", "Version", "22.14.0");

        // 2. Python 传统 32 位 Burn `.exe`：① 用户级在 `HKCU`（被 winget `installed.db` 接管）；② 机器级在 `HKLM\Software\WOW6432Node`（手动双击装的官方包）；
        //    同时写入 `SystemComponent == 1` 的子 MSI 项，验证子 MSI 必被跳过！
        let py_user_guid = "{B6CE88EB-2CE3-4D91-8EFC-425AE1F48CAF}";
        let py_user_dir = home.join(r"AppData\Local\Programs\Python\Python312");
        fs::create_dir_all(&py_user_dir).unwrap();
        sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\{py_user_guid}"), "DisplayName", "Python 3.12.10 (64-bit)");
        sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\{py_user_guid}"), "DisplayVersion", "3.12.10150.0");
        sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\{py_user_guid}"), "Publisher", "Python Software Foundation");
        sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\{py_user_guid}"), "BundleProviderKey", "CPython-3.12");
        sandbox.set_sz(
            Hkcu,
            &format!(r"{uninst_64}\{py_user_guid}"),
            "QuietUninstallString",
            r#""C:\Package Cache\python-3.12.10-amd64.exe" /uninstall /quiet"#,
        );
        sandbox.set_sz(Hkcu, r"Software\Python\PythonCore\3.12", "Version", "3.12.10");
        sandbox.set_sz(Hkcu, r"Software\Python\PythonCore\3.12\InstallPath", "", &py_user_dir.display().to_string());

        // 子 MSI 组件（`SystemComponent == 1`，若不过滤会误匹配或拆坏 Python！）
        let sub_msi_guid = "{9D09C9EF-A57C-422A-B79A-CC922079653A}";
        sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{sub_msi_guid}"), "DisplayName", "Python 3.12.10 Core Interpreter");
        sandbox.set_sz(
            Hklm,
            &format!(r"{uninst_64}\{sub_msi_guid}"),
            "InstallLocation",
            &py_user_dir.display().to_string(),
        );
        sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{sub_msi_guid}"), "SystemComponent", 1);
        sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{sub_msi_guid}"), "WindowsInstaller", 1);

        // 机器级手动安装的 Python 3.11（32 位 Burn 落在 `WOW6432Node`，不在 winget `installed.db` 中）
        let py_mach_guid = "{A1B2C3D4-1111-2222-3333-444455556666}";
        sandbox.set_sz(Hklm, &format!(r"{uninst_32}\{py_mach_guid}"), "DisplayName", "Python 3.11.9 (64-bit)");
        sandbox.set_sz(Hklm, &format!(r"{uninst_32}\{py_mach_guid}"), "DisplayVersion", "3.11.9150.0");
        sandbox.set_sz(Hklm, &format!(r"{uninst_32}\{py_mach_guid}"), "Publisher", "Python Software Foundation");
        sandbox.set_sz(Hklm, &format!(r"{uninst_32}\{py_mach_guid}"), "BundleProviderKey", "CPython-3.11");
        sandbox.set_sz(
            Hklm,
            &format!(r"{uninst_32}\{py_mach_guid}"),
            "QuietUninstallString",
            r#""C:\ProgramData\Package Cache\python-3.11.9-amd64.exe" /uninstall /quiet"#,
        );
        sandbox.set_sz(Hklm, r"Software\Python\PythonCore\3.11\InstallPath", "", r"C:\Program Files\Python311\");

        // 3. `uv` 与 `pyenv-win -r` 也写了 `Software\Python`，但必须优先归属版本管理器，绝不能误归官方安装包！
        let uv_py_dir = home.join(r"AppData\Roaming\uv\python\cpython-3.12.14-windows-x86_64-none");
        let pyenv_py_dir = home.join(r".pyenv\pyenv-win\versions\3.10.11");
        fs::create_dir_all(&uv_py_dir).unwrap();
        fs::create_dir_all(&pyenv_py_dir).unwrap();
        sandbox.set_sz(
            Hkcu,
            r"Software\Python\Astral\CPython3.12.14\InstallPath",
            "",
            &uv_py_dir.display().to_string(),
        );
        sandbox.set_sz(Hkcu, r"Software\Python\PythonCore\3.10\InstallPath", "", &pyenv_py_dir.display().to_string());

        // 4. 新版 `pymanager`：`HKCU\...\Uninstall\pymanager-<id>` + `ManagedByPyManager == 1`
        let pymgr_dir = home.join(r"AppData\Local\Python\pythoncore-3.14-64");
        fs::create_dir_all(&pymgr_dir).unwrap();
        sandbox.set_sz(
            Hkcu,
            &format!(r"{uninst_64}\pymanager-pythoncore-3.14-64"),
            "InstallLocation",
            &pymgr_dir.display().to_string(),
        );
        sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\pymanager-pythoncore-3.14-64"), "DisplayVersion", "3.14");
        sandbox.set_dword(Hkcu, &format!(r"{uninst_64}\pymanager-pythoncore-3.14-64"), "ManagedByPyManager", 1);
        sandbox.set_sz(
            Hkcu,
            &format!(r"{uninst_64}\pymanager-pythoncore-3.14-64"),
            "UninstallString",
            r#""C:\Program Files\PyManager\pymanager.exe" uninstall --yes --by-id "pythoncore-3.14-64""#,
        );

        // 5. Go 官方 `.msi`（测 `HKCU\Software\GoProgrammingLanguage\installLocation` 回退）与 Temurin `.msi`
        let go_guid = "{BBD247E5-0906-474C-9D90-E1B6C5874D58}";
        sandbox.set_sz(
            Hklm,
            &format!(r"{uninst_64}\{go_guid}"),
            "DisplayName",
            "Go Programming Language amd64 go1.24.1",
        );
        sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{go_guid}"), "WindowsInstaller", 1);
        sandbox.set_sz(Hkcu, r"Software\GoProgrammingLanguage", "installLocation", r"C:\Program Files\Go\");

        let temurin_guid = "{EDA66F05-1E77-48BF-96D1-D74358434223}";
        sandbox.set_sz(
            Hklm,
            &format!(r"{uninst_64}\{temurin_guid}"),
            "DisplayName",
            "Eclipse Temurin JDK with Hotspot 21.0.13.1+2 (x64)",
        );
        sandbox.set_sz(
            Hklm,
            &format!(r"{uninst_64}\{temurin_guid}"),
            "InstallLocation",
            r"C:\Program Files\Eclipse Adoptium\jdk-21.0.13-hotspot\",
        );
        sandbox.set_sz(
            Hklm,
            &format!(r"{uninst_64}\{temurin_guid}"),
            "UninstallString",
            &format!("MsiExec.exe /I{temurin_guid}"),
        );
        sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{temurin_guid}"), "WindowsInstaller", 1);

        // 6. Chocolatey：① 调 MSI/Burn 的 `python312`（连同两层空元包 `python` -> `python3` -> `python312`，且无关应用 `yt-dlp` 依赖 `python3` 绝不能被误带入，绝不加 `-x`）；
        //                ② 无 ARP 的外部解压包 `openjdk`（`lib\openjdk\openjdk.zip.txt`）。
        let choco_py_guid = "{77777777-8888-9999-AAAA-BBBBBBBBBBBB}";
        sandbox.set_sz(Hklm, &format!(r"{uninst_32}\{choco_py_guid}"), "DisplayName", "Python 3.12.6 (64-bit)");
        sandbox.set_sz(Hklm, &format!(r"{uninst_32}\{choco_py_guid}"), "InstallLocation", r"C:\Python312\");
        for (pkg, nuspec) in [
            (
                "python312",
                r#"<?xml version="1.0"?><package><metadata><id>python312</id><dependencies><dependency id="vcredist2015" /></dependencies></metadata></package>"#,
            ),
            (
                "python3",
                r#"<?xml version="1.0"?><package><metadata><id>python3</id><dependencies><dependency id="python312" version="[3.12.6]" /></dependencies></metadata></package>"#,
            ),
            (
                "python",
                r#"<?xml version="1.0"?><package><metadata><id>python</id><dependencies><dependency id="python3" version="[3.12.6]" /></dependencies></metadata></package>"#,
            ),
            (
                "yt-dlp",
                r#"<?xml version="1.0"?><package><metadata><id>yt-dlp</id><dependencies><dependency id="python3" /></dependencies></metadata></package>"#,
            ),
            ("openjdk", r#"<?xml version="1.0"?><package><metadata><id>openjdk</id></metadata></package>"#),
        ] {
            let dir = choco_root.join("lib").join(pkg);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("{pkg}.nuspec")), nuspec).unwrap();
        }
        let dot_reg_dir = choco_root.join(r".chocolatey\python312.3.12.6");
        fs::create_dir_all(&dot_reg_dir).unwrap();
        fs::write(
            dot_reg_dir.join(".registry"),
            format!(
                "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?>\
                <registrySnapshot><keys><key installerType=\"Custom\" displayName=\"Python 3.12.6\">\
                <KeyPath>HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{choco_py_guid}</KeyPath>\
                <InstallLocation><![CDATA[C:\\Python312\\]]></InstallLocation>\
                </key></keys></registrySnapshot>"
            ),
        )
        .unwrap();
        fs::write(
            choco_root.join(r"lib\openjdk\openjdk-27.0.1_windows-x64_bin.zip.txt"),
            "C:\\Program Files\\OpenJDK\\jdk-27.0.1\\release\r\nC:\\Program Files\\OpenJDK\\jdk-27.0.1\\bin\\java.exe\r\n",
        )
        .unwrap();

        // 7. Winget `installed.db`（把 `py_user_guid` 小写写入 `productcodes`，并检验读取后用户目录下零 `-shm`/`-wal` 生成！）
        let winget_state_dir = local_app.join(
            r"Packages\Microsoft.DesktopAppInstaller_8wekyb3d8bbwe\LocalState\Microsoft.Winget.Source_8wekyb3d8bbwe",
        );
        let winget_db_path = winget_state_dir.join("installed.db");
        write_test_winget_sqlite_db(
            &winget_db_path,
            &format!(
                "CREATE TABLE ids (rowid INTEGER PRIMARY KEY, id TEXT); \
                 CREATE TABLE versions (rowid INTEGER PRIMARY KEY, version TEXT); \
                 CREATE TABLE manifest (rowid INTEGER PRIMARY KEY, id INT64, version INT64); \
                 CREATE TABLE productcodes (rowid INTEGER PRIMARY KEY, productcode TEXT); \
                 CREATE TABLE productcodes_map (manifest INT64, productcode INT64); \
                 INSERT INTO ids VALUES (1, 'Python.Python.3.12'); \
                 INSERT INTO versions VALUES (1, '3.12.10'); \
                 INSERT INTO manifest VALUES (1, 1, 1); \
                 INSERT INTO productcodes VALUES (1, '{}'); \
                 INSERT INTO productcodes_map VALUES (1, 1);",
                py_user_guid.to_ascii_lowercase()
            ),
        );
        let before_bytes = fs::read(&winget_db_path).unwrap();

        let env_fn = |name: &str| match name {
            "LOCALAPPDATA" => Some(local_app.clone()),
            "ChocolateyInstall" => Some(choco_root.clone()),
            _ => None,
        };
        let discovered = discover_installers(&sandbox.root, &home, &env_fn);

        // 铁证：用户 `LocalState\...` 目录下只存在原始 `installed.db`，0 个 `-wal`/`-shm`/`-journal`，字节分毫不差！
        let state_files: Vec<String> = fs::read_dir(&winget_state_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(state_files, vec!["installed.db"], "读取 installed.db 绝不能产生 -wal/-shm 文件");
        assert_eq!(fs::read(&winget_db_path).unwrap(), before_bytes);

        let grounds_list = grounds(&home, &[], &[]);
        let classify_at = |rt: Runtime, ver: &str, dir: &Path| {
            let p = Place {
                managed: &home.join(".codamend/installs"),
                home: &home,
                on_path: false,
                grounds: &grounds_list,
                installers: &discovered,
            };
            let owner = classify(rt, &Version::parse(rt, ver).unwrap(), dir, p);
            let inst = Install {
                runtime: rt,
                version: Version::parse(rt, ver).unwrap(),
                exe: dir.join(rt.exe_name()),
                root: dir.to_owned(),
                arch: None,
                flavor: None,
                owner: owner.clone(),
                health: crate::model::Health::Unverified,
                size: None,
                mtime: 0,
            };
            (owner, uninstaller(&inst, &home))
        };

        // 验证 Node `.msi`
        let (o_node, u_node) = classify_at(Node, "22.14.0", Path::new(r"C:\Program Files\nodejs"));
        assert_eq!((o_node.kind, o_node.name.as_str()), (OwnerKind::System, "官方安装包"));
        assert_eq!(u_node.as_deref(), Some(&*format!("msiexec.exe /x \"{node_guid}\" /qn /norestart")));

        // 验证 winget 装的 Python Burn `.exe`（未被 `SystemComponent == 1` 子 MSI 干扰，精确走 `winget uninstall --product-code`）
        let (o_py_wg, u_py_wg) = classify_at(Python, "3.12.10", &py_user_dir);
        assert_eq!((o_py_wg.kind, o_py_wg.name.as_str()), (OwnerKind::Manager, "winget"));
        assert_eq!(
            u_py_wg.as_deref(),
            Some(&*format!(
                "winget uninstall --product-code \"{py_user_guid}\" --exact --silent --disable-interactivity --accept-source-agreements"
            ))
        );

        // 验证手动装的机器级 Python Burn `.exe`（`WOW6432Node`，不在 `installed.db`，保留 `QuietUninstallString`）
        let (o_py_manual, u_py_manual) = classify_at(Python, "3.11.9", Path::new(r"C:\Program Files\Python311"));
        assert_eq!((o_py_manual.kind, o_py_manual.name.as_str()), (OwnerKind::System, "官方安装包"));
        assert_eq!(
            u_py_manual.as_deref(),
            Some(r#""C:\ProgramData\Package Cache\python-3.11.9-amd64.exe" /uninstall /quiet"#)
        );

        // 验证归属优先级：即使 `uv` 和 `pyenv-win -r` 写了 PEP 514 `Software\Python`，仍然优先认作各自版本管理器！
        let (o_uv, u_uv) = classify_at(Python, "3.12.14", &uv_py_dir);
        assert_eq!((o_uv.kind, o_uv.name.as_str()), (OwnerKind::Manager, "uv"));
        assert_eq!(u_uv.as_deref(), Some("uv python uninstall cpython-3.12.14-windows-x86_64-none"));

        let (o_pyenv, u_pyenv) = classify_at(Python, "3.10.11", &pyenv_py_dir);
        assert_eq!((o_pyenv.kind, o_pyenv.name.as_str()), (OwnerKind::Manager, "pyenv-win"));
        assert_eq!(u_pyenv.as_deref(), Some("pyenv uninstall -f 3.10.11"));

        // 验证新版 `pymanager` 保留其 `--yes --by-id` 静默卸载命令
        let (o_pymgr, u_pymgr) = classify_at(Python, "3.14.0", &pymgr_dir);
        assert_eq!((o_pymgr.kind, o_pymgr.name.as_str()), (OwnerKind::Manager, "Python 安装管理器"));
        assert_eq!(
            u_pymgr.as_deref(),
            Some(r#""C:\Program Files\PyManager\pymanager.exe" uninstall --yes --by-id "pythoncore-3.14-64""#)
        );

        // 验证 Go `.msi` 与 Temurin `.msi` 静默卸载
        let (o_go, u_go) = classify_at(Go, "1.24.1", Path::new(r"C:\Program Files\Go"));
        assert_eq!(o_go.name, "官方安装包");
        assert_eq!(u_go.as_deref(), Some(&*format!("msiexec.exe /x \"{go_guid}\" /qn /norestart")));

        let (o_tem, u_tem) =
            classify_at(Java, "21.0.13", Path::new(r"C:\Program Files\Eclipse Adoptium\jdk-21.0.13-hotspot"));
        assert_eq!(o_tem.name, "官方安装包");
        assert_eq!(u_tem.as_deref(), Some(&*format!("msiexec.exe /x \"{temurin_guid}\" /qn /norestart")));

        // 验证 Chocolatey `.registry` XML（并列带上 `python`、`python3` 两层同族空元包，不含 `yt-dlp`，且严禁 `-x`！）
        let (o_choco, u_choco) = classify_at(Python, "3.12.6", Path::new(r"C:\Python312"));
        assert_eq!((o_choco.kind, o_choco.name.as_str()), (OwnerKind::Manager, "Chocolatey"));
        assert_eq!(u_choco.as_deref(), Some("choco uninstall python python3 python312 -y"));
        assert!(!u_choco.as_deref().unwrap().contains("-x"));

        // 验证 Chocolatey 无 ARP 外部解压包 `openjdk`（`*.zip.txt`）
        let (o_choco_jdk, u_choco_jdk) = classify_at(Java, "27.0.1", Path::new(r"C:\Program Files\OpenJDK\jdk-27.0.1"));
        assert_eq!((o_choco_jdk.kind, o_choco_jdk.name.as_str()), (OwnerKind::Manager, "Chocolatey"));
        assert_eq!(u_choco_jdk.as_deref(), Some("choco uninstall openjdk -y"));

        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn covers_all_11_windows_managers_relocated_junctions_multi_version_scoop_and_forged_repos() {
        use Runtime::*;
        use win_test_helpers::{cleanup_test_tree, make_test_junction};

        let base = sys::real_path(&sys::temp_dir("win-11-mgrs"));
        let home = base.join("user-home");
        let moved_disk = base.join("big-d-drive");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&moved_disk).unwrap();

        // 1. Scoop：① 通过 `~/.config/scoop/config.json` 搬家到 `big-d-drive\my-scoop`；
        //           ② `behind` 同时认 `shims` 与 `apps\<pkg>\current` Junction；
        //           ③ 单版本包给 `scoop uninstall`，多版本并存包（`20.11.0` + `22.11.0` + `current`）返回 `None`！
        let custom_scoop = moved_disk.join("my-scoop");
        fs::create_dir_all(custom_scoop.join("apps/scoop/current")).unwrap();
        fs::create_dir_all(custom_scoop.join("shims")).unwrap();
        fs::create_dir_all(custom_scoop.join("apps/go/1.24.1/bin")).unwrap();
        make_test_junction(&custom_scoop.join("apps/go/current"), &custom_scoop.join("apps/go/1.24.1"));
        fs::create_dir_all(custom_scoop.join("apps/nodejs/20.11.0")).unwrap();
        fs::create_dir_all(custom_scoop.join("apps/nodejs/22.11.0")).unwrap();
        make_test_junction(&custom_scoop.join("apps/nodejs/current"), &custom_scoop.join("apps/nodejs/22.11.0"));
        fs::create_dir_all(home.join(".config/scoop")).unwrap();
        fs::write(
            home.join(".config/scoop/config.json"),
            serde_json::json!({ "root_path": custom_scoop.display().to_string() }).to_string(),
        )
        .unwrap();

        assert!(behind(&[custom_scoop.join("shims")]).contains(&custom_scoop), "behind 必须认 Scoop shims");
        assert!(
            behind(&[custom_scoop.join("apps/go/current/bin")]).contains(&custom_scoop),
            "behind 必须认 Scoop current 联接"
        );

        // 2. `nvm-windows`：`%LocalAppData%\nvm\settings.txt` 中的 `root:` 指向 `big-d-drive\nvm-versions`
        let custom_nvm_versions = moved_disk.join("nvm-versions");
        fs::create_dir_all(custom_nvm_versions.join("v20.18.0")).unwrap();
        fs::create_dir_all(home.join("AppData/Local/nvm")).unwrap();
        fs::write(
            home.join("AppData/Local/nvm/settings.txt"),
            format!("root: {}\r\npath: C:\\nvm4w\\nodejs\r\n", custom_nvm_versions.display()),
        )
        .unwrap();

        // 3. `fnm`：原位 `%AppData%\fnm` 是指向 `big-d-drive\fnm-data` 的目录联接（Junction）！
        let moved_fnm = moved_disk.join("fnm-data");
        fs::create_dir_all(moved_fnm.join("aliases")).unwrap();
        fs::create_dir_all(moved_fnm.join("node-versions/v22.12.0/installation")).unwrap();
        make_test_junction(&home.join("AppData/Roaming/fnm"), &moved_fnm);

        // 4. `pyenv-win`：克隆在 `~/.pyenv/.git`，且 `versions` 子目录单独用 Junction 挪到了 `big-d-drive\all-pythons`！
        let moved_pythons = moved_disk.join("all-pythons");
        fs::create_dir_all(moved_pythons.join("3.12.8")).unwrap();
        fs::create_dir_all(home.join(".pyenv/.git")).unwrap();
        fs::create_dir_all(home.join(".pyenv/pyenv-win/libexec")).unwrap();
        fs::create_dir_all(home.join(".pyenv/pyenv-win/bin")).unwrap();
        fs::write(home.join(".pyenv/pyenv-win/libexec/pyenv.vbs"), "").unwrap();
        fs::write(home.join(".pyenv/pyenv-win/bin/pyenv.bat"), "").unwrap();
        make_test_junction(&home.join(".pyenv/pyenv-win/versions"), &moved_pythons);
        assert!(
            !stray(&home.join(".pyenv/pyenv-win/versions/3.12.8"), &home),
            "克隆在 ~/.pyenv 的真 pyenv-win 不算 stray"
        );

        // 5. `uv`：`.local\bin\python3.12.exe` 模拟 47KB `uv.Trampoline` 内嵌 UTF-8 `UV_PYTHON_PATH`，由 `behind` 反推搬家后的 `uv` 目录！
        let moved_uv = moved_disk.join("moved-uv");
        let uv_py_exe = moved_uv.join(r"python\cpython-3.12.14-windows-x86_64-none\python.exe");
        fs::create_dir_all(uv_py_exe.parent().unwrap()).unwrap();
        fs::write(&uv_py_exe, b"MZ").unwrap();
        fs::write(moved_uv.join(r"python\.lock"), "").unwrap();
        let local_bin = home.join(".local/bin");
        fs::create_dir_all(&local_bin).unwrap();
        let mut trampoline = b"MZ-mock-uv.Trampoline\0U\0V\0_\0P\0Y\0T\0H\0O\0N\0_\0P\0A\0T\0H\0".to_vec();
        trampoline.extend_from_slice(uv_py_exe.display().to_string().as_bytes());
        trampoline.push(0);
        fs::write(local_bin.join("python3.12.exe"), &trampoline).unwrap();
        let uv_behind = behind(std::slice::from_ref(&local_bin));
        assert!(
            uv_behind.contains(&moved_uv),
            "behind 必须能从 uv.Trampoline 的 UV_PYTHON_PATH 反推搬家后的 uv 根目录"
        );

        // 6. `mise` 实验态：`installs\java\temurin-21.0.6+7.0.LTS` Junction 指向 `i\java-temurin-21-a1b2c3`
        let mise_root = home.join("AppData/Local/mise");
        let mise_store = mise_root.join("i/java-temurin-21-a1b2c3");
        fs::create_dir_all(mise_store.join("bin")).unwrap();
        fs::create_dir_all(mise_root.join("installs/java")).unwrap();
        make_test_junction(&mise_root.join("installs/java/temurin-21.0.6+7.0.LTS"), &mise_store);
        make_test_junction(&mise_root.join("installs/java/latest"), &mise_store);

        // 7. `conda`：验证 `environments.txt` 带 BOM 的 Windows 绝对路径 + 全部 5 种 Windows `# cmd:` 形态！
        type CondaCmdFmt = fn(&Path) -> String;
        let conda_bases: [(&str, CondaCmdFmt); 5] = [
            ("c-script", |b| format!("# cmd: {}\\Scripts\\conda-script.py create -n e1\r\n", b.display())),
            ("c-pip", |b| format!("# cmd: {}\\Scripts\\conda create -n e2\r\n", b.display())),
            ("c-mamba", |b| format!("# cmd: \"{}\\Library\\bin\\mamba.exe\" create -n e3\r\n", b.display())),
            ("c-standalone", |b| format!("# cmd: {}\\_conda.exe create -n e4\r\n", b.display())),
            ("c-ctor", |_| "# cmd: constructor --platform win-64\r\n".to_owned()),
        ];
        let mut env_lines = String::from("\u{feff}");
        for (i, (bname, fmt_cmd)) in conda_bases.iter().enumerate() {
            let bdir = moved_disk.join(bname);
            fs::create_dir_all(bdir.join("conda-meta")).unwrap();
            fs::create_dir_all(bdir.join("condabin")).unwrap();
            if *bname == "c-ctor" {
                fs::write(bdir.join("conda-meta/history"), fmt_cmd(&bdir)).unwrap();
                env_lines.push_str(&format!("{}\r\n", bdir.display()));
            } else {
                let edir = moved_disk.join(format!("conda-env-{i}"));
                fs::create_dir_all(edir.join("conda-meta")).unwrap();
                fs::write(edir.join("conda-meta/history"), fmt_cmd(&bdir)).unwrap();
                env_lines.push_str(&format!("{}\r\n", edir.display()));
            }
        }
        fs::create_dir_all(home.join(".conda")).unwrap();
        fs::write(home.join(".conda/environments.txt"), env_lines).unwrap();

        let grounds_list = grounds(&home, &[], &uv_behind);
        for (bname, _) in &conda_bases {
            assert!(
                grounds_list.contains(&moved_disk.join(bname)),
                "conda base `{bname}` 应当通过 environments.txt + history 识别进 grounds"
            );
        }

        let eval = |rt: Runtime, ver: &str, root: &Path| {
            let p = Place {
                managed: &home.join(".codamend/installs"),
                home: &home,
                on_path: false,
                grounds: &grounds_list,
                installers: &[],
            };
            let owner = classify(rt, &Version::parse(rt, ver).unwrap(), root, p);
            let inst = Install {
                runtime: rt,
                version: Version::parse(rt, ver).unwrap(),
                exe: root.join(rt.exe_name()),
                root: root.to_owned(),
                arch: None,
                flavor: None,
                owner: owner.clone(),
                health: crate::model::Health::Unverified,
                size: None,
                mtime: 0,
            };
            (owner, uninstaller(&inst, &home))
        };

        // Scoop 单版本 vs 多版本禁卸
        let (o_scoop_go, u_scoop_go) = eval(Go, "1.24.1", &custom_scoop.join("apps/go/1.24.1"));
        assert_eq!((o_scoop_go.name.as_str(), u_scoop_go.as_deref()), ("Scoop", Some("scoop uninstall go")));

        let (o_scoop_multi, u_scoop_multi) = eval(Node, "20.11.0", &custom_scoop.join("apps/nodejs/20.11.0"));
        assert_eq!(o_scoop_multi.name, "Scoop");
        assert_eq!(o_scoop_multi.remove, None, "Scoop 多版本并存时绝不能建议 scoop uninstall");
        assert_eq!(u_scoop_multi, None);

        // nvm-windows `settings.txt` `root:` 搬家识别
        // 同时让 `keeper` 通过 `NVM_HOME` 看到该 `settings.txt`（无需改进程环境变量，直接在版本父目录或 grounds 验证）：
        fs::write(custom_nvm_versions.join("settings.txt"), format!("root: {}\r\n", custom_nvm_versions.display()))
            .unwrap();
        let (o_nvm, u_nvm) = eval(Node, "20.18.0", &custom_nvm_versions.join("v20.18.0"));
        assert_eq!((o_nvm.name.as_str(), u_nvm.as_deref()), ("nvm-windows", Some("nvm uninstall 20.18.0")));

        // fnm Junction 搬家识别
        let (o_fnm, u_fnm) = eval(Node, "22.12.0", &moved_fnm.join("node-versions/v22.12.0/installation"));
        assert_eq!((o_fnm.name.as_str(), u_fnm.as_deref()), ("fnm", Some("fnm uninstall 22.12.0")));

        // Volta（`uninstaller` 必为 `None`）
        let (o_volta, u_volta) = eval(Node, "20.18.0", &home.join("AppData/Local/Volta/tools/image/node/20.18.0"));
        assert_eq!((o_volta.name.as_str(), u_volta), ("Volta", None));

        // pyenv-win 架级 Junction 搬家识别
        let (o_pyenv, u_pyenv) = eval(Python, "3.12.8", &moved_pythons.join("3.12.8"));
        assert_eq!((o_pyenv.name.as_str(), u_pyenv.as_deref()), ("pyenv-win", Some("pyenv uninstall -f 3.12.8")));

        // uv 经 `uv.Trampoline` `behind` 搬家识别
        let (o_uv, u_uv) = eval(Python, "3.12.14", &moved_uv.join("python/cpython-3.12.14-windows-x86_64-none"));
        assert_eq!(
            (o_uv.name.as_str(), u_uv.as_deref()),
            ("uv", Some("uv python uninstall cpython-3.12.14-windows-x86_64-none"))
        );

        // jabba 全路径 `<ground>\bin\jabba.exe uninstall {dir}`（不依赖注册表 PATH）
        let jabba_jdk = home.join(".jabba/jdk/zulu@1.17.0-0");
        let (o_jabba, u_jabba) = eval(Java, "17.0.0", &jabba_jdk);
        let want_jabba_exe = ui::CommandDialect::host().call_program(&home.join(r".jabba\bin\jabba.exe"), &home);
        assert_eq!(o_jabba.name, "jabba");
        assert_eq!(u_jabba.as_deref(), Some(&*format!("{want_jabba_exe} uninstall zulu@1.17.0-0")));

        // mise `i\<label>-<hash>` Junction 反查 `installs\java\temurin-21.0.6+7.0.LTS`
        let (o_mise, u_mise) = eval(Java, "21.0.6", &mise_store);
        assert_eq!(
            (o_mise.name.as_str(), u_mise.as_deref()),
            ("mise", Some("mise uninstall java@temurin-21.0.6+7.0.LTS"))
        );

        // pnpm
        let (o_pnpm, u_pnpm) = eval(Node, "20.11.0", &home.join("AppData/Local/pnpm/nodejs/20.11.0"));
        assert_eq!((o_pnpm.name.as_str(), u_pnpm.as_deref()), ("pnpm env", Some("pnpm env remove --global 20.11.0")));

        // 8. 防伪造铁律核验：
        // ① `C:\Program Files` 通过真实 DACL `only_root_writes` 判定为管理员目录，而 `%TEMP%`、`C:\my-repo`、`C:\inetpub` 严禁混过！
        assert!(installed(Path::new(r"C:\Program Files\nodejs")));
        assert!(!installed(Path::new(r"C:\inetpub\wwwroot\node")));
        assert!(!installed(Path::new(r"C:\inetpub\nvm\v20.11.0")));
        assert!(!installed(Path::new(r"C:\my-repo\vendor\nvm\v20.11.0")));
        assert!(!installed(&base));
        assert!(!guarded(&base));

        let (o_inetpub, _) = eval(Node, "20.11.0", Path::new(r"C:\inetpub\wwwroot\nvm\v20.11.0"));
        assert_ne!(o_inetpub.kind, OwnerKind::Manager);
        assert_ne!(o_inetpub.kind, OwnerKind::System);

        let (o_crepo, _) = eval(Node, "20.11.0", Path::new(r"C:\my-repo\vendor\nvm\v20.11.0"));
        assert_ne!(o_crepo.kind, OwnerKind::Manager);

        // ② 真实 `git init` + `git add` 提交进仓库索引的伪造运行时（即便放在被识别的目录中）也必被 `git::tracks` 拦截为 `stray`！
        let git_repo = base.join("evil-repo");
        fs::create_dir_all(git_repo.join("vendor/nvm/v20.11.0")).unwrap();
        fs::write(git_repo.join("vendor/nvm/settings.txt"), "").unwrap();
        fs::write(git_repo.join("vendor/nvm/v20.11.0/python.exe"), "fake").unwrap();
        let git_ok = std::process::Command::new("git")
            .current_dir(&git_repo)
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .args(["init", "-q"])
            .status()
            .is_ok_and(|s| s.success())
            && std::process::Command::new("git")
                .current_dir(&git_repo)
                .env("GIT_CONFIG_GLOBAL", "NUL")
                .args(["add", "-f", "vendor/nvm/v20.11.0/python.exe"])
                .status()
                .is_ok_and(|s| s.success());
        if git_ok {
            assert!(git::tracks(&git_repo.join("vendor/nvm/v20.11.0")));
            assert!(stray(&git_repo.join("vendor/nvm/v20.11.0"), &home));
            let (o_tracked, u_tracked) = eval(Python, "3.12.0", &git_repo.join("vendor/nvm/v20.11.0"));
            assert_ne!(o_tracked.kind, OwnerKind::Manager);
            assert_eq!(u_tracked, None);
        }

        // ③ 本机真实 `WindowsApps\python3.exe`（若宿主机存在 `!PythonRedirector`）与 `%Temp%\bun-node-*` 临时目录识别
        let real_host_stub = Path::new(r"C:\Users\Administrator\AppData\Local\Microsoft\WindowsApps\python3.exe");
        if real_host_stub.symlink_metadata().is_ok() {
            assert!(is_store_stub(real_host_stub));
        }
        let real_host_winget = Path::new(r"C:\Users\Administrator\AppData\Local\Microsoft\WindowsApps\winget.exe");
        if real_host_winget.symlink_metadata().is_ok() {
            assert!(!is_store_stub(real_host_winget));
        }
        assert!(is_temp(Path::new(r"C:\Users\ADMINI~1\AppData\Local\Temp\bun-node-744846f84")));

        // ④ 本机若存在真实 `uv.Trampoline`（`.local\bin\python3.12.exe`），只读验证 PE `RT_RCDATA` `UV_PYTHON_PATH` 提取
        let real_uv_tramp = Path::new(r"C:\Users\Administrator\.local\bin\python3.12.exe");
        if real_uv_tramp.is_file() {
            let extracted = extract_uv_trampoline_target(real_uv_tramp);
            assert!(extracted.is_some(), "应能从真实 uv.Trampoline PE 资源读取 UV_PYTHON_PATH");
        }

        // ⑤ `listed` 在 Windows 下能列出无 `bin` 布局及经 Junction 搬家的版本可执行目录，同时排除虚拟环境 `pyvenv.cfg`
        fs::create_dir_all(moved_pythons.join("venv-like")).unwrap();
        fs::write(moved_pythons.join("venv-like/pyvenv.cfg"), "home = x\n").unwrap();
        let listed_bins = listed(&grounds_list);
        assert!(listed_bins.contains(&home.join(".pyenv/pyenv-win/versions").join("3.12.8")));
        assert!(!listed_bins.iter().any(|p| p.ends_with("venv-like")));
        assert!(listed_bins.contains(&moved_fnm.join("node-versions/v22.12.0/installation")));

        cleanup_test_tree(&base);
    }

    #[cfg(windows)]
    #[test]
    fn handles_choco_dotted_ids_unpacked_winget_db_java_vendor_fallbacks_and_anti_popup_filter() {
        use crate::win::registry::RegHive::{Hkcu, Hklm};
        use Runtime::*;
        use win_test_helpers::{TestRegSandbox, write_test_winget_sqlite_db};

        let sandbox = TestRegSandbox::new("edgecases");
        let home = sys::real_path(&sys::temp_dir("win-edge-owner"));
        let local_app = home.join("AppData/Local");
        let choco_root = home.join("choco-dot");
        let uninst_64 = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";

        // 1. Chocolatey 含点号包名：`nodejs`（空元包）-> `nodejs.install`（实际载荷包，`.chocolatey\nodejs.install.22.14.0\.registry`）
        let node_choco_guid = "{12345678-ABCD-EF01-2345-6789ABCDEF01}";
        sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{node_choco_guid}"), "DisplayName", "Node.js");
        sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{node_choco_guid}"), "DisplayVersion", "22.14.0");
        sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{node_choco_guid}"), "WindowsInstaller", 1);
        sandbox.set_sz(Hklm, r"Software\Node.js", "InstallPath", r"C:\Program Files\nodejs\");
        sandbox.set_sz(Hklm, r"Software\Node.js", "Version", "22.14.0");

        for (pkg, nuspec) in [
            (
                "nodejs.install",
                r#"<?xml version="1.0"?><package><metadata><id>nodejs.install</id></metadata></package>"#,
            ),
            (
                "nodejs",
                r#"<?xml version="1.0"?><package><metadata><id>nodejs</id><dependencies><dependency id="nodejs.install" version="[22.14.0]" /></dependencies></metadata></package>"#,
            ),
        ] {
            let d = choco_root.join("lib").join(pkg);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join(format!("{pkg}.nuspec")), nuspec).unwrap();
        }
        let snap = choco_root.join(r".chocolatey\nodejs.install.22.14.0");
        fs::create_dir_all(&snap).unwrap();
        fs::write(
            snap.join(".registry"),
            format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><registrySnapshot><keys><key installerType=\"Msi\">\
                 <KeyPath>HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{node_choco_guid}</KeyPath>\
                 <InstallLocation><![CDATA[C:\\Program Files\\nodejs\\]]></InstallLocation></key></keys></registrySnapshot>"
            ),
        )
        .unwrap();

        // 2. Server 非打包态 Winget `Microsoft\WinGet\State\defaultState\...\installed.db` + Microsoft OpenJDK / Oracle JavaSoft 专属键回退
        let ms_jdk_guid = "{C6327818-924B-4976-92A3-522FBCD5F725}";
        sandbox.set_sz(
            Hklm,
            &format!(r"{uninst_64}\{ms_jdk_guid}"),
            "DisplayName",
            "Microsoft Build of OpenJDK 21.0.12",
        );
        sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{ms_jdk_guid}"), "DisplayVersion", "21.0.12.101");
        sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{ms_jdk_guid}"), "WindowsInstaller", 1);
        sandbox.set_sz(
            Hklm,
            r"Software\Microsoft\JDK\21.0.12.101\hotspot\MSI",
            "Path",
            r"C:\Program Files\Microsoft\jdk-21\",
        );

        let unpacked_db =
            local_app.join(r"Microsoft\WinGet\State\defaultState\Microsoft.Winget.Source_8wekyb3d8bbwe\installed.db");
        write_test_winget_sqlite_db(
            &unpacked_db,
            &format!(
                "CREATE TABLE productcodes (rowid INTEGER PRIMARY KEY, productcode TEXT); \
                 INSERT INTO productcodes VALUES (1, '{}');",
                ms_jdk_guid.to_ascii_lowercase()
            ),
        );

        let oracle_guid = "{7CD8D9DB-19F2-57B0-8F04-99DA5B3C62D4}";
        sandbox.set_sz(
            Hklm,
            &format!(r"{uninst_64}\{oracle_guid}"),
            "DisplayName",
            "Java(TM) SE Development Kit 17.0.9",
        );
        sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{oracle_guid}"), "DisplayVersion", "17.0.9");
        sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{oracle_guid}"), "Publisher", "Oracle Corporation");
        sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{oracle_guid}"), "WindowsInstaller", 1);
        sandbox.set_sz(Hklm, r"Software\JavaSoft\JDK\17.0.9", "JavaHome", r"C:\Program Files\Java\jdk-17");

        // 3. 防弹窗过滤：非 MSI 且只有不带静默参数的 GUI `UninstallString` 时绝不能原样采用！
        sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\CustomGuiGo"), "DisplayName", "Custom Go GUI Installer");
        sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\CustomGuiGo"), "InstallLocation", r"D:\CustomGo");
        sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\CustomGuiGo"), "UninstallString", r#""D:\CustomGo\unins000.exe""#);

        // 4. `REG_EXPAND_SZ` 展开：`InstallLocation` 与 `QuietUninstallString` 含 `%ProgramFiles%` / `%USERPROFILE%` 时必须先展开；
        //    而误存为 `REG_SZ` 的未展开 `%USERPROFILE%\...` 保持字面语义不展开。
        let expand_go_guid = "{55555555-6666-7777-8888-999999999999}";
        sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{expand_go_guid}"), "DisplayName", "Go Expanded MSI");
        sandbox.set_expand_sz(
            Hklm,
            &format!(r"{uninst_64}\{expand_go_guid}"),
            "InstallLocation",
            r"%ProgramFiles%\ExpandedGo\",
        );
        sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{expand_go_guid}"), "WindowsInstaller", 1);

        sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\ExpandUserPy"), "DisplayName", "User Expanded Python");
        sandbox.set_expand_sz(
            Hkcu,
            &format!(r"{uninst_64}\ExpandUserPy"),
            "InstallLocation",
            r"%USERPROFILE%\ExpandedPy313\",
        );
        sandbox.set_expand_sz(
            Hkcu,
            &format!(r"{uninst_64}\ExpandUserPy"),
            "QuietUninstallString",
            r#""%USERPROFILE%\ExpandedPy313\uninst.exe" /quiet"#,
        );

        sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\LiteralSzUnexpanded"), "DisplayName", "Literal REG_SZ");
        sandbox.set_sz(
            Hkcu,
            &format!(r"{uninst_64}\LiteralSzUnexpanded"),
            "InstallLocation",
            r"%USERPROFILE%\ShouldNotExpand",
        );

        let env_fn = |name: &str| match name {
            "LOCALAPPDATA" => Some(local_app.clone()),
            "ChocolateyInstall" => Some(choco_root.clone()),
            "PROGRAMFILES" => Some(PathBuf::from(r"C:\Program Files")),
            _ => None,
        };
        let discovered = discover_installers(&sandbox.root, &home, &env_fn);

        // 验证非打包态 `WinGet\State\...` 同样零 `-wal`/`-shm` 残留
        let unpacked_files: Vec<String> = fs::read_dir(unpacked_db.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(unpacked_files, vec!["installed.db"]);

        assert!(
            !discovered.iter().any(|e| e.key_name == "LiteralSzUnexpanded"),
            "REG_SZ 未展开的相对前缀不应被误当绝对路径收进 installers"
        );

        let check = |rt: Runtime, ver: &str, dir: &str| {
            let p = Place {
                managed: &home.join(".codamend/installs"),
                home: &home,
                on_path: false,
                grounds: &[],
                installers: &discovered,
            };
            classify(rt, &Version::parse(rt, ver).unwrap(), Path::new(dir), p)
        };

        let choco_node = check(Node, "22.14.0", r"C:\Program Files\nodejs");
        assert_eq!(
            (choco_node.name.as_str(), choco_node.remove.as_deref()),
            ("Chocolatey", Some("choco uninstall nodejs nodejs.install -y"))
        );

        let wg_ms_jdk = check(Java, "21.0.12", r"C:\Program Files\Microsoft\jdk-21");
        assert_eq!(wg_ms_jdk.name, "winget");
        assert!(wg_ms_jdk.remove.as_deref().unwrap().contains(ms_jdk_guid));

        let oracle_jdk = check(Java, "17.0.9", r"C:\Program Files\Java\jdk-17");
        assert_eq!(
            (oracle_jdk.name.as_str(), oracle_jdk.remove.as_deref()),
            ("官方安装包", Some(&*format!("msiexec.exe /x \"{oracle_guid}\" /qn /norestart")))
        );

        let gui_go = check(Go, "1.24.0", r"D:\CustomGo");
        assert_eq!(gui_go.name, "官方安装包");
        assert_eq!(gui_go.remove, None, "无静默参数的 GUI 卸载程序必须置为 None 防弹窗阻塞");

        let expanded_go = check(Go, "1.24.1", r"C:\Program Files\ExpandedGo");
        assert_eq!(
            (expanded_go.name.as_str(), expanded_go.remove.as_deref()),
            ("官方安装包", Some(&*format!("msiexec.exe /x \"{expand_go_guid}\" /qn /norestart")))
        );

        let exp_py_dir = home.join("ExpandedPy313");
        let expanded_py = check(Python, "3.13.2", &exp_py_dir.display().to_string());
        let want_py_uninst = format!("\"{}\\uninst.exe\" /quiet", exp_py_dir.display());
        assert_eq!(
            (expanded_py.name.as_str(), expanded_py.remove.as_deref()),
            ("官方安装包", Some(want_py_uninst.as_str()))
        );

        // 4. CI `C:\hostedtoolcache\windows` 与全局 Scoop `--global`
        assert!(installed(Path::new(r"C:\Program Files\Java\jdk-17")));
        let global_scoop_dir = home.join("global-scoop");
        fs::create_dir_all(home.join(".config/scoop")).unwrap();
        fs::write(
            home.join(".config/scoop/config.json"),
            serde_json::json!({ "global_path": global_scoop_dir.display().to_string() }).to_string(),
        )
        .unwrap();
        fs::create_dir_all(global_scoop_dir.join("apps/scoop/current")).unwrap();
        fs::create_dir_all(global_scoop_dir.join("apps/temurin21-jdk/21.0.5")).unwrap();
        let g_list = grounds(&home, &[], &[]);
        let p_global = Place {
            managed: &home.join(".codamend/installs"),
            home: &home,
            on_path: false,
            grounds: &g_list,
            installers: &[],
        };
        let o_gscoop = classify(
            Java,
            &Version::parse(Java, "21.0.5").unwrap(),
            &global_scoop_dir.join("apps/temurin21-jdk/21.0.5"),
            p_global,
        );
        assert_eq!(
            (o_gscoop.name.as_str(), o_gscoop.remove.as_deref()),
            ("Scoop", Some("scoop uninstall --global temurin21-jdk"))
        );

        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn recognizes_ci_hostedtoolcache_with_runner_env_while_blocking_forged_or_git_tracked_dirs() {
        use Runtime::*;

        let base = sys::real_path(&sys::temp_dir("win-ci-toolcache"));
        let home = base.join("user-home");
        // 模拟 `windows-latest` 下继承了盘根可写 ACE（`only_root_writes == false`）的 `hostedtoolcache\windows`。
        let toolcache = base.join(r"hostedtoolcache\windows");
        let py_root = toolcache.join(r"Python\3.11.9\x64");
        let node_root = toolcache.join(r"node\20.18.0\x64");
        let jdk_root = toolcache.join(r"Java_Temurin-Hotspot_jdk\21.0.5-11\x64");
        let deep_pkg = node_root.join(r"node_modules\evil\node");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&py_root).unwrap();
        fs::create_dir_all(&deep_pkg).unwrap();
        fs::create_dir_all(jdk_root.join("bin")).unwrap();

        // 1. 普通开发机（无 `RUNNER_TOOL_CACHE` / `AGENT_TOOLSDIRECTORY`，且未锁紧管理员 DACL）：伪造 `hostedtoolcache\windows` 必被拦截！
        assert!(!win_imp::only_root_writes(&toolcache), "测试目录必须模拟未锁紧 DACL 的情形");
        assert!(!installed_with_env(&py_root, &|_| None));
        let plain_grounds = grounds(&home, &[], &designated(&|_| None));
        assert!(!plain_grounds.contains(&toolcache));
        let plain_owner = classify(
            Python,
            &Version::parse(Python, "3.11.9").unwrap(),
            &py_root,
            Place {
                managed: &home.join(".codamend/installs"),
                home: &home,
                on_path: false,
                grounds: &plain_grounds,
                installers: &[],
            },
        );
        assert_ne!(
            plain_owner.kind,
            OwnerKind::Manager,
            "未设 CI 变量且未锁紧 DACL 的伪造 hostedtoolcache 绝不能过 genuine"
        );

        // 2. CI 环境（设置 `RUNNER_TOOL_CACHE` 或 `AGENT_TOOLSDIRECTORY`）：`<Tool>\<Ver>\<Arch>` 3 层精确归属 `"CI 工具缓存"`（无卸载命令）。
        for var_name in ["RUNNER_TOOL_CACHE", "AGENT_TOOLSDIRECTORY"] {
            let ci_env = |k: &str| (k == var_name).then(|| toolcache.clone());
            let desig = designated(&ci_env);
            assert!(desig.contains(&toolcache), "{var_name} 应当进入 designated");
            assert!(installed_with_env(&py_root, &ci_env), "{var_name} 下的真实目录应当被 installed 认可");
            assert!(installed_with_env(&jdk_root, &ci_env));

            let ci_grounds = grounds(&home, &[], &desig);
            let ci_listed = listed(&ci_grounds);
            assert!(ci_listed.contains(&py_root));
            assert!(ci_listed.contains(&jdk_root.join("bin")));

            let place = Place {
                managed: &home.join(".codamend/installs"),
                home: &home,
                on_path: false,
                grounds: &ci_grounds,
                installers: &[],
            };
            let o_py = classify(Python, &Version::parse(Python, "3.11.9").unwrap(), &py_root, place);
            assert_eq!(
                (o_py.kind, o_py.name.as_str(), o_py.remove.as_deref()),
                (OwnerKind::Manager, "CI 工具缓存", None)
            );
            let inst = Install {
                runtime: Python,
                version: Version::parse(Python, "3.11.9").unwrap(),
                exe: py_root.join("python.exe"),
                root: py_root.clone(),
                arch: None,
                flavor: None,
                owner: o_py,
                health: crate::model::Health::Unverified,
                size: None,
                mtime: 0,
            };
            assert_eq!(uninstaller(&inst, &home), None);

            // 超过 `<Tool>\<Ver>\<Arch>` 3 层（如 `node_modules` 内部）被 `Keeper::fits` 拦下
            let o_deep = classify(Node, &Version::parse(Node, "20.18.0").unwrap(), &deep_pkg, place);
            assert_ne!(o_deep.kind, OwnerKind::Manager);
        }

        // 3. 即使在 `RUNNER_TOOL_CACHE` 之内，凡被 `git::tracks` 跟踪或带 `.git` 仓库的目录一律拒绝！
        let tracked_repo = toolcache.join("forged-repo");
        let tracked_rt = tracked_repo.join(r"1.0.0\x64");
        fs::create_dir_all(&tracked_rt).unwrap();
        fs::write(tracked_rt.join("python.exe"), "fake").unwrap();
        let git_ok = std::process::Command::new("git")
            .current_dir(&tracked_repo)
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .args(["init", "-q"])
            .status()
            .is_ok_and(|s| s.success())
            && std::process::Command::new("git")
                .current_dir(&tracked_repo)
                .env("GIT_CONFIG_GLOBAL", "NUL")
                .args(["add", "-f", "1.0.0/x64/python.exe"])
                .status()
                .is_ok_and(|s| s.success());
        let ci_env = |k: &str| (k == "RUNNER_TOOL_CACHE").then(|| toolcache.clone());
        if git_ok {
            assert!(!installed_with_env(&tracked_rt, &ci_env), "git::tracks 跟踪的路径在 RUNNER_TOOL_CACHE 下也必被拒");
            let ci_grounds = grounds(&home, &[], &designated(&ci_env));
            let o_forged = classify(
                Python,
                &Version::parse(Python, "3.11.0").unwrap(),
                &tracked_rt,
                Place {
                    managed: &home.join(".codamend/installs"),
                    home: &home,
                    on_path: false,
                    grounds: &ci_grounds,
                    installers: &[],
                },
            );
            assert_ne!(o_forged.kind, OwnerKind::Manager);
        }

        // 4. 通过独立子进程验证真实进程环境变量 `RUNNER_TOOL_CACHE` 驱动公开 `owner::installed`（父进程 0 次 `set_var`）。
        let exe = std::env::current_exe().unwrap();
        let child = std::process::Command::new(exe)
            .env("RUNNER_TOOL_CACHE", &toolcache)
            .env("CODAMEND_OWNER_CI_PROBE_DIR", &py_root)
            .args(["--exact", "owner::tests::ci_toolcache_env_child_probe", "--nocapture"])
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "子进程 RUNNER_TOOL_CACHE 公开 installed 校验失败: {}",
            String::from_utf8_lossy(&child.stderr)
        );

        win_test_helpers::cleanup_test_tree(&base);
    }

    #[cfg(windows)]
    #[test]
    fn ci_toolcache_env_child_probe() {
        let Ok(probe_dir) = std::env::var("CODAMEND_OWNER_CI_PROBE_DIR") else {
            return;
        };
        let p = Path::new(&probe_dir);
        assert!(installed(p), "子进程中设置了 RUNNER_TOOL_CACHE 时 owner::installed 应当返回 true");
    }

    #[cfg(windows)]
    #[test]
    fn in_app_data_excludes_appdata_local_temp_while_keeping_real_app_dirs() {
        // 1. 常规家目录下的 `apps`：`AppData\Local\Temp\...` 必为 `false`，同级 `AppData\Local\pipx\...` 为 `true`
        let real_like_apps =
            vec![PathBuf::from(r"C:\Users\Alice\AppData\Local"), PathBuf::from(r"C:\Users\Alice\AppData\Roaming")];
        assert!(!in_app_data(Path::new(r"C:\Users\Alice\AppData\Local\Temp\codamend-run\.venv"), &real_like_apps));
        assert!(!in_app_data(Path::new(r"c:\users\alice\appdata\local\TEMP\venv"), &real_like_apps));
        assert!(in_app_data(Path::new(r"c:\users\alice\appdata\local\pipx\venvs\black"), &real_like_apps));

        // 2. 测试 `home` 自身建在 `%TEMP%\codamend-xxx` 下时：
        //    `<test_home>\work\proj\.venv` 与 `<test_home>\AppData\Local\Temp\...` 均为 `false`，
        //    而 `<test_home>\AppData\Local\pipx\...` 相对 `<test_home>\AppData\Local` 首段为 `pipx`，仍为 `true`！
        let test_home = sys::real_path(&sys::temp_dir("win-appdata"));
        fs::create_dir_all(test_home.join(r"AppData\Local\pipx\venvs\ruff")).unwrap();
        fs::create_dir_all(test_home.join(r"AppData\Roaming\uv\tools")).unwrap();
        let test_apps = app_dirs(&test_home);
        assert!(!in_app_data(&test_home.join(r"work\proj\.venv"), &test_apps));
        assert!(!in_app_data(&test_home.join(r"AppData\Local\Temp\scratch\.venv"), &test_apps));
        assert!(in_app_data(&test_home.join(r"AppData\Local\pipx\venvs\ruff"), &test_apps));
        assert!(in_app_data(&test_home.join(r"appdata\local\pipx\venvs\ruff"), &test_apps));
        assert!(in_app_data(&test_home.join(r"AppData\Roaming\uv\tools"), &test_apps));

        // 3. `Users/<user>/AppData/...` 分支（无 `apps` 命中，如其他账户路径）：
        //    `Users\Bob\AppData\Local\Temp\...` 为 `false`，`Users\Bob\AppData\Local\uv\...` 与 `Users\Bob\AppData\Roaming\...` 为 `true`
        assert!(!in_app_data(Path::new(r"C:\Users\Bob\AppData\Local\Temp\some-venv"), &[]));
        assert!(!in_app_data(Path::new(r"C:\USERS\BOB\APPDATA\LOCAL\TEMP\some-venv"), &[]));
        assert!(in_app_data(Path::new(r"C:\Users\Bob\AppData\Local\uv\tools\ruff"), &[]));
        assert!(in_app_data(Path::new(r"C:\Users\Bob\AppData\Roaming\Python\Python312"), &[]));
        assert!(in_app_data(Path::new(r"C:\Users\Bob\.claude\venv"), &[]));

        // 4. 多字节中文字符恰好跨过 `users/`（6 字节）或 `dir` 字节长度边界时绝不 panic
        let apps_27 = vec![PathBuf::from(r"C:\Users\Administrator\.roo")];
        assert!(!in_app_data(Path::new(r"E:\a学习资料\proj\.venv"), &apps_27));
        assert!(!in_app_data(Path::new(r"E:\1234567890123456789\学习\proj\.venv"), &apps_27));

        win_test_helpers::cleanup_test_tree(&test_home);
    }

    #[cfg(windows)]
    #[test]
    fn windows_embedded_third_party_runtimes_are_bundled_and_never_hijack_host_app_msi() {
        use Runtime::*;
        let home = Path::new(r"C:\Users\Administrator");
        let managed = Path::new(r"C:\Users\Administrator\.codamend\installs");

        // 宿主软件 MySQL Workbench 8.0 在 Uninstall 注册表中有自己的 MSI 记录，但内嵌的 python.exe 必须归为“应用自带”且无卸载命令！
        let installers = [InstallerEntry {
            install_location: PathBuf::from(r"C:\Program Files\MySQL\MySQL Workbench 8.0"),
            display_name: "MySQL Workbench 8.0 CE".into(),
            display_version: Some("8.0.40".into()),
            publisher: Some("Oracle Corporation".into()),
            key_name: "{5DB37C50-C843-42EC-B379-755B6B436E1D}".into(),
            uninstall_string: Some("MsiExec.exe /I{5DB37C50-C843-42EC-B379-755B6B436E1D}".into()),
            is_msi: true,
            is_machine_wide: true,
            managed_by: Some(WindowsPackageSource::OfficialInstaller),
        }];

        let check = |rt: Runtime, ver: &str, raw_root: &str| -> Owner {
            let v = Version::parse(rt, ver).unwrap();
            let place = Place { managed, home, on_path: false, grounds: &[], installers: &installers };
            classify(rt, &v, Path::new(raw_root), place)
        };

        let wb = check(Python, "3.12.2", r"C:\Program Files\MySQL\MySQL Workbench 8.0");
        assert_eq!(wb.kind, OwnerKind::Bundled, "MySQL Workbench 内嵌 Python 绝不能归为官方安装包: {wb:?}");
        assert_eq!(wb.remove, None, "绝不能给出卸载宿主软件 MySQL Workbench 的 msiexec 命令");

        let bundled_cases = [
            (Python, "3.12.2", r"C:\Program Files\MySQL\MySQL Shell 8.0\lib\Python3.12"),
            (Python, "3.11.4", r"D:\PostgreSQL\12\pgAdmin 4\python"),
            (Python, "3.7.4", r"D:\Program Files (x64)\FormatFactory\FFModules\python"),
            (Node, "18.15.0", r"D:\vsstudio\MSBuild\Microsoft\VisualStudio\NodeJs"),
            (Python, "3.11.3", r"D:\vsstudio\Common7\IDE\CommonExtensions\Microsoft\VC\SecurityIssueAnalysis\python"),
            (Python, "3.11.11", r"E:\tools\blender-4.5.3-windows-x64\4.5\python"),
            (Python, "3.11.13", r"E:\WeGameApps\英雄联盟（含经典模式）\Cross\coach\agent\lol_ai_coach\Python311"),
            (
                Python,
                "3.10.3",
                r"D:\Android\android-sdk\ndk\26.3.11579264\toolchains\llvm\prebuilt\windows-x86_64\python3",
            ),
            (Node, "24.24.0", r"E:\harness\codex\codex-runtimes\codex-primary-runtime\dependencies\node"),
            (Python, "3.12.16", r"E:\harness\codex\codex-runtimes\codex-primary-runtime\dependencies\python"),
            (Node, "24.22.1", r"E:\harness\codex\app\app\resources\cua_node"),
            (Node, "24.21.0", r"E:\harness\dsh\resources\runtime\primary-runtime\dependencies\node"),
            (Node, "24.21.0", r"D:\DeepSeekHarness\data\dsh-runtimes\dsh-primary-runtime\dependencies\node"),
            (Node, "22.23.2", r"C:\Users\Administrator\AppData\Local\Doubao\User Data\sandbox_runtime\bases\c98c\node"),
            (
                Python,
                "3.14.6",
                r"C:\Users\Administrator\AppData\Local\Quark\User Data\quark-agent\resources\runtimes\python\3.14.6",
            ),
            (
                Node,
                "20.18.0",
                r"C:\Users\Administrator\AppData\Roaming\zcbrowser\agent\codex-runtime\bin\codex-resources\node",
            ),
        ];
        for (rt, ver, raw) in bundled_cases {
            let o = check(rt, ver, raw);
            assert_eq!(o.kind, OwnerKind::Bundled, "宿主软件内嵌运行时必须归为应用自带: {raw} -> {o:?}");
            assert!(!o.adoptable(), "{raw} 不应可被推荐 adopt");
        }

        // 用户自己解压放在 D:\tool\node 的真独立 Node 必须保持 OwnerKind::Standalone（可推荐 adopt）
        let real_standalone = check(Node, "24.21.0", r"D:\tool\node");
        assert_eq!(real_standalone.kind, OwnerKind::Standalone);
        assert!(real_standalone.adoptable());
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

    #[cfg(windows)]
    #[test]
    fn windows_inetpub_web_roots_are_not_standalone_or_adoptable() {
        let v = Version::parse(Runtime::Node, "20.11.0").unwrap();
        let home = Path::new(r"C:\Users\Alice");
        let managed = Path::new(r"C:\Users\Alice\.codamend\installs");
        for web_dir in [r"C:\inetpub\wwwroot", r"C:\inetpub\wwwroot\node", r"D:\InetPub\site\bin\node"] {
            let p = Place { managed, home, on_path: false, grounds: &[], installers: &[] };
            let o = classify(Runtime::Node, &v, Path::new(web_dir), p);
            assert_eq!(o.kind, OwnerKind::Bundled, "{web_dir} 不得归为 Standalone");
            assert!(!o.adoptable(), "{web_dir} 绝不能推荐用户或 AI 登记");
        }
    }
}
