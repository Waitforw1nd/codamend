//! Python 虚拟环境的体检与修复。
//!
//! 虚拟环境只是一个指向基础解释器的壳。基础解释器被卸载、搬走或随系统升级换了小版本，
//! 它就会失效，但里面装好的包都还在。小版本相同的解释器二进制兼容，重新接上即可复活。

use std::{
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
    let v = Version::parse(Runtime::Python, name.strip_prefix("python")?)?;
    (v.nums.len() == 2).then_some(v.nums)
}

pub fn inspect(root: &Path) -> Option<Venv> {
    let cfg = fs::read_to_string(root.join("pyvenv.cfg")).ok()?;
    let libs: Vec<_> = fs::read_dir(root.join("lib"))
        .ok()?
        .flatten()
        .filter(|e| e.path().join("site-packages").is_dir())
        .filter_map(|e| minor_of(e.file_name().to_str()?))
        .collect();
    // 存在多个小版本目录时无法判断归属，不碰。
    let [minor] = libs.as_slice() else { return None };
    if cfg.to_ascii_lowercase().contains("pypy") {
        return None;
    }
    let damage = match fs::canonicalize(root.join("bin/python")) {
        Err(_) => Some(Damage::BaseMissing),
        // `--copies` 建出来的环境自带解释器，但仍靠 home 找标准库。
        Ok(real) if real.starts_with(root) => {
            let home = field(&cfg, "home").map(PathBuf::from);
            home.is_some_and(|h| !h.is_dir()).then_some(Damage::BaseMissing)
        }
        Ok(real) => real
            .file_name()
            .and_then(|n| minor_of(n.to_str()?))
            .filter(|now| now != minor)
            .map(|now| Damage::Drift { now: format!("{}.{}", now[0], now[1]) }),
    };
    Some(Venv { root: root.to_owned(), minor: minor.clone(), damage })
}

/// 它靠哪个解释器启动。失效的环境没有。
pub fn base(root: &Path) -> Option<PathBuf> {
    let real = fs::canonicalize(root.join("bin/python")).ok()?;
    if !real.starts_with(root) {
        return Some(real);
    }
    // `--copies` 建出来的环境自带解释器，但标准库还在原来那份里。
    let cfg = fs::read_to_string(root.join("pyvenv.cfg")).ok()?;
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
    pub fn successor<'a>(&self, installs: &'a [Install]) -> Option<&'a Install> {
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
            steps.push(Step::Write { path: cfg, before: Some(before), after, why });
        }
        (!steps.is_empty()).then_some(steps)
    }

    /// 真正启动一次，确认标准库能加载且小版本对得上。
    pub fn works(&self) -> bool {
        let mut cmd = Command::new(self.root.join("bin/python"));
        cmd.args(["-I", "-S", "-c", "import sys,encodings,json;print('%d.%d'%sys.version_info[:2])"]);
        cmd.env_remove("PYTHONHOME").env_remove("PYTHONPATH").current_dir("/");
        sys::capture(&mut cmd).is_ok_and(|o| o.ok && o.stdout.trim() == self.minor_text())
    }
}

fn rewrite(cfg: &str, base: &Install) -> String {
    let mut out = String::with_capacity(cfg.len());
    for line in cfg.split_inclusive('\n') {
        let (body, end) = line.strip_suffix('\n').map_or((line, ""), |b| (b, "\n"));
        let key = body.split('=').next().unwrap_or_default().trim();
        let value = match key {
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
