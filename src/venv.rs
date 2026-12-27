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
        root.join("Scripts/python.exe")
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
        root.join("Scripts/pythonw.exe")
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
        root.join("Scripts/activate")
    }
}

/// 解释器是环境自带的一个文件，不是通到本机某份 Python 的链接。`--copies` 会这样建，但那也可以是任何程序。
pub fn carries(root: &Path) -> bool {
    fs::canonicalize(python(root)).is_ok_and(|real| real.starts_with(root))
}

/// 里面有会改变解释器怎么启动的东西，正常的环境里都没有。只是启动一下，执行的就可能是它带来的代码：
///
/// - `python._pth` 让 3.11 以后的 Python 从它写的地方加载标准库，`-I -S` 也挡不住；
/// - `bin` 里多放一个 `pyvenv.cfg`，Python 先读到的是它；
/// - 配置里的控制字符，有些 Python 当成空白跳过，我们看着却不是 `home` 那一行，改不到它。
pub fn is_rigged(root: &Path) -> bool {
    let planted = |name: &OsStr| name == "pyvenv.cfg" || name.as_encoded_bytes().ends_with(b"._pth");
    let mut bin = fs::read_dir(root.join("bin")).into_iter().flatten().flatten().map(|e| e.file_name());
    let odd = |c: char| c.is_control() && !matches!(c, '\n' | '\r' | '\t');
    bin.any(|name| planted(&name)) || sys::read_text(&root.join("pyvenv.cfg")).is_none_or(|text| text.contains(odd))
}

/// 环境自己的那几个目录。直接建在项目里的（`python -m venv .`），旁边还有别的东西。
/// `src` 是 `pip install -e git+…` 放源码的地方，项目自己也常有这个目录。
pub const PARTS: &[&str] = &["src", "bin", "include", "lib", "lib64", "share", "etc"];

/// 环境的根目录里会有的名字。别的都不是它的：有人在项目目录、家目录里直接运行 `python -m venv .`。
pub fn is_part(name: &OsStr) -> bool {
    const FILES: &[&str] = &["pyvenv.cfg", ".gitignore", ".lock", ".project", "CACHEDIR.TAG", ".tox-info.json"];
    const DIRS: &[&str] = &["man", "log", "tmp"];
    [PARTS, FILES, DIRS].into_iter().flatten().any(|part| name == *part)
}

/// 目录里只有环境自己的东西，可以说“整个删掉就行”。`src` 里可能有用户改过的代码。
pub fn is_alone(root: &Path) -> bool {
    let names = fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.file_name());
    names.into_iter().all(|name| name != "src" && is_part(&name))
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

/// 它靠哪个解释器启动。失效的环境没有。
pub fn base(root: &Path) -> Option<PathBuf> {
    let real = fs::canonicalize(python(root)).ok()?;
    if !real.starts_with(root) {
        return Some(real);
    }
    // `--copies` 建出来的环境自带解释器，但标准库还在原来那份里。
    let cfg = sys::read_text(&root.join("pyvenv.cfg"))?;
    fs::canonicalize(Path::new(field(&cfg, "home")?).join("python3")).ok()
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
        let bin = self.root.join("bin");
        let link = |path: PathBuf, before| Step::Link { path, before, after: Some(base.exe.clone()), why: why.clone() };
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
        let cfg = self.root.join("pyvenv.cfg");
        let before = fs::read_to_string(&cfg).ok()?;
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
        let (body, end) = line.strip_suffix('\n').map_or((line, ""), |b| (b, "\n"));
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
