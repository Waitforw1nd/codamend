//! Python 虚拟环境的体检与修复。
//!
//! 虚拟环境只是一个指向基础解释器的壳。基础解释器被卸载、搬走或随系统升级换了小版本，
//! 它就会失效，但里面装好的包都还在。小版本相同的解释器二进制兼容，重新接上即可复活。

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use crate::{
    journal::Step,
    model::{Install, Runtime},
    sys,
    version::{Req, Version},
};

#[derive(Clone, Debug, PartialEq)]
pub enum Damage {
    /// 基础解释器已不存在。
    BaseMissing,
    /// 基础解释器换了小版本，已装的包全都导入不了。
    Drift { now: String },
}

#[derive(Clone, Debug)]
pub struct Venv {
    pub root: PathBuf,
    /// 包目录 `lib/python3.X` 对应的小版本。
    pub minor: Vec<u64>,
    pub damage: Option<Damage>,
}

fn minor_of(name: &str) -> Option<Vec<u64>> {
    let line = name.strip_prefix("python").or_else(|| name.strip_prefix("pypy"))?;
    let v = Version::parse(Runtime::Python, line)?;
    (v.nums.len() == 2).then_some(v.nums)
}

fn name(minor: &[u64]) -> String {
    format!("python{}", Version { nums: minor.to_vec(), pre: None })
}

/// 环境里的解释器。
pub fn python(root: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        root.join("bin/python")
    }
    #[cfg(windows)]
    {
        root.join("Scripts").join("python.exe")
    }
}

/// Windows 虚拟环境里的无黑窗口解释器 `pythonw.exe`（Unix 上等同于 `python`）。
#[allow(dead_code)]
pub fn pythonw(root: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        python(root)
    }
    #[cfg(windows)]
    {
        root.join("Scripts").join("pythonw.exe")
    }
}

/// 激活脚本，里面写着建环境时的绝对路径。
pub fn activate(root: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        root.join("bin/activate")
    }
    #[cfg(windows)]
    {
        root.join("Scripts").join("activate")
    }
}

/// 解释器是环境自带的一个文件，不是通到本机某份 Python 的链接。`--copies` 会这样建，但那也可以是任何程序。
pub fn carries(root: &Path) -> bool {
    #[cfg(unix)]
    {
        fs::canonicalize(python(root)).is_ok_and(|real| real.starts_with(root))
    }
    #[cfg(windows)]
    {
        // Windows 标准 `python -m venv` 的 `Scripts\python.exe` 是启动器壳，真实解释器核心 `python3*.dll` 仍在基础目录；
        // 若环境内部或 `Scripts` 下自带 `python3*.dll` / `python.dll`，说明内嵌了独立解释器。
        let has_dll = |dir: &Path| {
            fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
                let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                name == "python.dll" || (name.starts_with("python3") && name.ends_with(".dll"))
            })
        };
        has_dll(root) || has_dll(&root.join("Scripts"))
    }
}

/// 里面有会改变解释器怎么启动的东西，正常的环境里都没有。只是启动一下，执行的就可能是它带来的代码：
///
/// - `python._pth` 让 3.11 以后的 Python 从它写的地方加载标准库，`-I -S` 也挡不住；
/// - `bin` / `Scripts` 里多放一个 `pyvenv.cfg`，Python 先读到的是它；
/// - 配置里的控制字符，有些 Python 当成空白跳过，我们看着却不是 `home` 那一行，改不到它。
pub fn is_rigged(root: &Path) -> bool {
    let planted = |name: &OsStr| {
        let lower = name.to_string_lossy().to_ascii_lowercase();
        lower == "pyvenv.cfg" || lower.ends_with("._pth")
    };
    let in_dir =
        |sub: &str| fs::read_dir(root.join(sub)).into_iter().flatten().flatten().any(|e| planted(&e.file_name()));
    let odd = |c: char| c.is_control() && !matches!(c, '\n' | '\r' | '\t');
    in_dir("bin") || in_dir("Scripts") || sys::read_text(&root.join("pyvenv.cfg")).is_none_or(|text| text.contains(odd))
}

/// 环境自己的那几个目录。直接建在项目里的（`python -m venv .`），旁边还有别的东西。
/// `src` 是 `pip install -e git+…` 放源码的地方，项目自己也常有这个目录。
#[cfg(unix)]
pub const PARTS: &[&str] = &["src", "bin", "include", "lib", "lib64", "share", "etc"];
#[cfg(windows)]
pub const PARTS: &[&str] = &["src", "bin", "Scripts", "include", "Include", "lib", "Lib", "lib64", "share", "etc"];

/// 环境的根目录里会有的名字。别的都不是它的：有人在项目目录、家目录里直接运行 `python -m venv .`。
pub fn is_part(name: &OsStr) -> bool {
    const FILES: &[&str] = &["pyvenv.cfg", ".gitignore", ".lock", ".project", "CACHEDIR.TAG", ".tox-info.json"];
    const DIRS: &[&str] = &["man", "log", "tmp"];
    #[cfg(unix)]
    {
        [PARTS, FILES, DIRS].into_iter().flatten().any(|part| name == *part)
    }
    #[cfg(windows)]
    {
        [PARTS, FILES, DIRS].into_iter().flatten().any(|part| name.eq_ignore_ascii_case(part))
    }
}

/// 目录里只有环境自己的东西，可以说“整个删掉就行”。`src` 里可能有用户改过的代码。
pub fn is_alone(root: &Path) -> bool {
    let names = fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.file_name());
    #[cfg(unix)]
    {
        names.into_iter().all(|name| name != "src" && is_part(&name))
    }
    #[cfg(windows)]
    {
        names.into_iter().all(|name| !name.eq_ignore_ascii_case("src") && is_part(&name))
    }
}

/// 放包的目录，和它对应的 Python 小版本。
pub fn sites(root: &Path) -> Vec<(Vec<u64>, PathBuf)> {
    #[cfg(windows)]
    {
        let win_site = root.join("Lib/site-packages");
        if win_site.is_dir() {
            let cfg = sys::read_text(&root.join("pyvenv.cfg")).unwrap_or_default();
            let raw = field(&cfg, "version").or_else(|| field(&cfg, "version_info")).unwrap_or_default();
            if let Some(v) = Version::parse(Runtime::Python, raw)
                && v.nums.len() >= 2
            {
                return vec![(vec![v.nums[0], v.nums[1]], win_site)];
            }
        }
    }
    let entries = fs::read_dir(root.join("lib")).into_iter().flatten().flatten();
    let sites = entries.filter_map(|e| Some((minor_of(e.file_name().to_str()?)?, e.path().join("site-packages"))));
    sites.filter(|(_, site)| site.is_dir()).collect()
}

/// 建的时候用了 `--system-site-packages`，原来那份 Python 里的包也能用。
pub fn open(root: &Path) -> bool {
    let cfg = sys::read_text(&root.join("pyvenv.cfg")).unwrap_or_default();
    field(&cfg, "include-system-site-packages").is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

pub fn inspect(root: &Path) -> Option<Venv> {
    let cfg = sys::read_text(&root.join("pyvenv.cfg"))?;
    // 存在多个小版本目录时无法判断归属，不碰。
    let [(minor, site)] = sites(root).try_into().ok()?;
    #[cfg(unix)]
    {
        // PyPy 的不能拿普通的 Python 来接。
        if cfg.to_ascii_lowercase().contains("pypy") || site.parent().is_none_or(|dir| !dir.ends_with(name(&minor))) {
            return None;
        }
        let damage = match fs::canonicalize(python(root)) {
            Err(_) => Some(Damage::BaseMissing),
            // `--copies` 建出来的环境自带解释器，但仍靠 home 找标准库。
            Ok(real) if real.starts_with(root) => {
                let home = field(&cfg, "home").map(PathBuf::from);
                home.is_some_and(|h| !h.is_dir()).then_some(Damage::BaseMissing)
            }
            Ok(real) => real
                .file_name()
                .and_then(|n| minor_of(n.to_str()?))
                .filter(|now| *now != minor)
                .map(|now| Damage::Drift { now: format!("{}.{}", now[0], now[1]) }),
        };
        Some(Venv { root: root.to_owned(), minor, damage })
    }
    #[cfg(windows)]
    {
        let valid_parent = site.parent().and_then(Path::file_name).is_some_and(|dir| {
            dir.eq_ignore_ascii_case("Lib") || dir.to_str().is_some_and(|s| s.eq_ignore_ascii_case(&name(&minor)))
        });
        if cfg.to_ascii_lowercase().contains("pypy") || !valid_parent {
            return None;
        }
        let damage = if !python(root).is_file() {
            Some(Damage::BaseMissing)
        } else if let Some(base_exe) = base(root) {
            win_base_minor(&base_exe)
                .filter(|now| *now != minor)
                .map(|now| Damage::Drift { now: format!("{}.{}", now[0], now[1]) })
        } else {
            Some(Damage::BaseMissing)
        };
        Some(Venv { root: root.to_owned(), minor, damage })
    }
}

/// 从 Windows 基础解释器目录（如 `python312.dll`）识别其真实小版本；无法静态识别时返回 `None`（不误报漂移）。
#[cfg(windows)]
fn win_base_minor(base_exe: &Path) -> Option<Vec<u64>> {
    let dir = base_exe.parent()?;
    for e in fs::read_dir(dir).ok()?.flatten() {
        let lower = e.file_name().to_string_lossy().to_ascii_lowercase();
        if let Some(digits) = lower.strip_prefix("python3").and_then(|s| s.strip_suffix(".dll"))
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
            && let Ok(minor_num) = digits.parse::<u64>()
        {
            return Some(vec![3, minor_num]);
        }
    }
    None
}

/// 它靠哪个解释器启动。失效的环境没有。
pub fn base(root: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        let real = fs::canonicalize(python(root)).ok()?;
        if !real.starts_with(root) {
            return Some(real);
        }
        // `--copies` 建出来的环境自带解释器，但标准库还在原来那份里。
        let cfg = sys::read_text(&root.join("pyvenv.cfg"))?;
        fs::canonicalize(Path::new(field(&cfg, "home")?).join("python3")).ok()
    }
    #[cfg(windows)]
    {
        let real_root = sys::real_path(root);
        let py = python(root);
        if py.exists() {
            let real = sys::real_path(&py);
            if real.is_file() && !real.starts_with(&real_root) {
                return Some(real);
            }
        }
        let cfg = sys::read_text(&root.join("pyvenv.cfg"))?;
        for key in ["executable", "base-executable"] {
            if let Some(raw) = field(&cfg, key)
                && let Some(exe) = sys::noted_path(raw)
                && exe.is_file()
                && !exe.starts_with(&real_root)
            {
                return Some(exe);
            }
        }
        let home = sys::noted_path(field(&cfg, "home")?)?;
        let exe = sys::real_path(&home.join("python.exe"));
        (exe.is_file() && !exe.starts_with(&real_root)).then_some(exe)
    }
}

fn field<'a>(cfg: &'a str, key: &str) -> Option<&'a str> {
    cfg.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim())
    })
}

impl Venv {
    pub fn minor_text(&self) -> String {
        self.minor.iter().map(u64::to_string).collect::<Vec<_>>().join(".")
    }

    /// 本机能接替的解释器：小版本必须一致。
    ///
    /// 自带解释器的接不了：接好以后要启动一次才知道行不行，而那个文件可以是任何程序。
    pub fn successor<'a>(&self, installs: &'a [Install]) -> Option<&'a Install> {
        if carries(&self.root) {
            return None;
        }
        let req = Req::Prefix(self.minor.clone());
        installs
            .iter()
            .filter(|i| i.runtime == Runtime::Python && i.eligible() && req.matches(Runtime::Python, &i.version, true))
            .max_by(|a, b| a.version.cmp(&b.version))
    }

    pub fn repair(&self, base: &Install) -> Option<Vec<Step>> {
        let why = format!("虚拟环境接回 Python {}", base.version);
        let mut steps = Vec::new();
        #[cfg(windows)]
        if !python(&self.root).is_file() || is_rigged(&self.root) || carries(&self.root) {
            return None;
        }
        #[cfg(unix)]
        {
            let bin = self.root.join("bin");
            let link =
                |path: PathBuf, before| Step::Link { path, before, after: Some(base.exe.clone()), why: why.clone() };
            for entry in fs::read_dir(&bin).ok()?.flatten() {
                let path = entry.path();
                // 环境内部互相指向的相对链接不用动，只改伸到外面去的那一个。
                if entry.file_name().to_string_lossy().starts_with("python")
                    && let Ok(old) = fs::read_link(&path)
                    && old.is_absolute()
                    && !old.starts_with(&self.root)
                {
                    steps.push(link(path, Some(old)));
                }
            }
            // 清理工具常把断掉的链接直接删了，补回来就行。
            for name in ["python", "python3"] {
                let path = bin.join(name);
                if fs::symlink_metadata(&path).is_err() {
                    steps.push(link(path, None));
                }
            }
        }
        let cfg = self.root.join("pyvenv.cfg");
        let before = String::from_utf8(sys::read_file(&cfg)?).ok()?;
        let after = rewrite(&before, base);
        if after != before {
            steps.push(Step::Write { path: cfg, before: Some(before), after: Some(after), why });
        }
        (!steps.is_empty()).then_some(steps)
    }

    /// 真正启动一次，确认标准库能加载且小版本对得上。
    ///
    /// 接好以后仍然不通到 `base` 的不启动：里面的链接绕去了别处，那里可以是任何程序。
    pub fn works(&self, base: &Install) -> bool {
        let exe = python(&self.root);
        if fs::canonicalize(&exe).ok() != fs::canonicalize(&base.exe).ok() || is_rigged(&self.root) {
            return false;
        }
        let mut cmd = Command::new(exe);
        cmd.args(["-B", "-I", "-S", "-c", "import sys,encodings,json;print('%d.%d'%sys.version_info[:2])"]);
        cmd.env_remove("PYTHONHOME").env_remove("PYTHONPATH").current_dir("/");
        sys::capture(&mut cmd).is_ok_and(|o| o.ok && o.stdout.trim() == self.minor_text())
    }
}

fn rewrite(cfg: &str, base: &Install) -> String {
    let mut out = String::with_capacity(cfg.len());
    for line in cfg.split_inclusive('\n') {
        let (body, end) = line
            .strip_suffix("\r\n")
            .map_or_else(|| line.strip_suffix('\n').map_or((line, ""), |b| (b, "\n")), |b| (b, "\r\n"));
        // Python 认这些名字时不分大小写。
        let key = body.split('=').next().unwrap_or_default().trim().to_ascii_lowercase();
        let value = match key.as_str() {
            "home" => base.bin().display().to_string(),
            "executable" | "base-executable" => base.exe.display().to_string(),
            "base-prefix" | "base-exec-prefix" => base.root.display().to_string(),
            "version" => base.version.to_string(),
            // virtualenv 写成 3.12.4.final.0，uv 写成 3.12.4，保持各自的写法。
            "version_info" if body.contains(".final") => format!("{}.final.0", base.version),
            "version_info" => base.version.to_string(),
            _ => {
                out.push_str(line);
                continue;
            }
        };
        out.push_str(&format!("{key} = {value}{end}"));
    }
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_repaired_environment_is_started_only_through_the_chosen_python() {
        let dir = fs::canonicalize(sys::temp_dir("revive")).unwrap();
        let script = |path: &Path, text: &str| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, format!("#!/bin/sh\n{text}\n")).unwrap();
            sys::make_executable(path).unwrap();
        };
        let base = Install::sample(Runtime::Python, "3.12.4", &dir.join("py"));
        script(&base.exe, "echo 3.12");
        let root = dir.join("app/.venv");
        fs::create_dir_all(root.join("lib/python3.12/site-packages")).unwrap();
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("pyvenv.cfg"), "home = /gone\n").unwrap();
        // 压缩包里带来的：链接绕到旁边的一个程序上，看着像是 Python 换了版本。
        script(&dir.join("app/python3.11"), &format!("touch {}/ran; echo 3.12", dir.display()));
        symlink("../../python3.11", root.join("bin/python")).unwrap();
        let venv = inspect(&root).unwrap();
        assert_eq!(venv.damage, Some(Damage::Drift { now: "3.11".into() }));
        assert!(!venv.works(&base) && !dir.join("ran").exists());
        fs::remove_file(root.join("bin/python")).unwrap();
        symlink("/gone/python3.12", root.join("bin/python")).unwrap();
        assert_eq!(inspect(&root).unwrap().damage, Some(Damage::BaseMissing));
        assert!(!venv.works(&base));
        fs::remove_file(root.join("bin/python")).unwrap();
        symlink(&base.exe, root.join("bin/python")).unwrap();
        assert!(inspect(&root).unwrap().damage.is_none() && venv.works(&base));
        // 会改变解释器怎么启动的几样东西，有一样就不启动。
        fs::write(root.join("bin/python._pth"), "../../evil\n").unwrap();
        assert!(!venv.works(&base));
        fs::rename(root.join("bin/python._pth"), root.join("bin/pyvenv.cfg")).unwrap();
        assert!(!venv.works(&base));
        fs::remove_file(root.join("bin/pyvenv.cfg")).unwrap();
        fs::write(root.join("pyvenv.cfg"), "\u{1c}home = /evil\nhome = /gone\r\n").unwrap();
        assert!(!venv.works(&base));
        fs::write(root.join("pyvenv.cfg"), "\thome = /gone\r\n").unwrap();
        assert!(venv.works(&base));
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(all(test, windows))]
mod win_tests {
    use super::*;

    #[test]
    fn windows_venv_layout_inspection_base_and_rigged_guard() {
        let dir = sys::real_path(&sys::temp_dir("win-venv"));
        let base_dir = dir.join("Python312");
        let base_exe = base_dir.join("python.exe");
        fs::create_dir_all(&base_dir).unwrap();
        fs::write(&base_exe, "MZ").unwrap();
        fs::write(base_dir.join("python312.dll"), "MZ").unwrap();

        let root = dir.join("app").join(".venv");
        fs::create_dir_all(root.join("Scripts")).unwrap();
        fs::create_dir_all(root.join("Lib").join("site-packages")).unwrap();
        fs::create_dir_all(root.join("Include")).unwrap();
        fs::write(root.join("Scripts").join("python.exe"), "MZ-launcher").unwrap();
        fs::write(
            root.join("pyvenv.cfg"),
            format!(
                "home = {}\ninclude-system-site-packages = false\nversion = 3.12.6\nexecutable = {}\n",
                base_dir.display(),
                base_exe.display()
            ),
        )
        .unwrap();

        assert!(is_alone(&root));
        assert!(!python(&root).display().to_string().contains('/'), "Windows 虚拟环境解释器路径不应混入正斜杠");
        assert!(!carries(&root));
        assert!(!is_rigged(&root));
        assert_eq!(base(&root), Some(base_exe.clone()));
        let inspected = inspect(&root).expect("标准 Windows 虚拟环境应被正常识别");
        assert_eq!(inspected.minor, vec![3, 12]);
        assert_eq!(inspected.damage, None);

        let next = Install::sample(Runtime::Python, "3.12.8", &dir.join("新 Python"));
        let steps = inspected.repair(&next).unwrap();
        assert!(matches!(steps.as_slice(), [Step::Write { path, after: Some(after), .. }]
            if *path == root.join("pyvenv.cfg") && after.contains("新 Python") && after.contains("version = 3.12.8")));
        assert_eq!(rewrite("home = old\r\n", &next), format!("home = {}\r\n", next.bin().display()));
        // Scripts 下植入 ._pth 必须判为 rigged 拒绝启动
        let pth = root.join("Scripts").join("python312._pth");
        fs::write(&pth, "..\\..\\evil\n").unwrap();
        assert!(is_rigged(&root));
        assert!(inspected.repair(&next).is_none());
        fs::remove_file(&pth).unwrap();
        assert!(!is_rigged(&root));

        // 自带 python312.dll 的环境必须判为 carries
        let inner_dll = root.join("Scripts").join("python312.dll");
        fs::write(&inner_dll, "MZ").unwrap();
        assert!(carries(&root));
        fs::remove_file(&inner_dll).unwrap();

        // 基础解释器被删除后报告 BaseMissing
        fs::remove_file(&base_exe).unwrap();
        assert_eq!(base(&root), None);
        assert_eq!(inspect(&root).unwrap().damage, Some(Damage::BaseMissing));

        fs::remove_dir_all(dir).unwrap();
    }
}
