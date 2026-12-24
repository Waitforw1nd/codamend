//! `~/.codamend` 的目录布局、登记表与配置。

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    model::{Install, Runtime},
    sys,
};

pub struct Layout {
    pub root: PathBuf,
}

impl Layout {
    /// 所有垫片都是指向它的符号链接。
    pub fn program(&self) -> PathBuf {
        self.root.join("bin/codamend")
    }
    /// 放在 PATH 最前，只含运行时自己的命令。
    pub fn shims(&self) -> PathBuf {
        self.root.join("shims")
    }
    /// 放在 PATH 最后，收纳 `npm i -g` 之类装出来的命令；位置决定了它不可能遮住已有命令。
    pub fn extras(&self) -> PathBuf {
        self.root.join("extras")
    }
    pub fn installs(&self) -> PathBuf {
        self.root.join("installs")
    }
    /// JAVA_HOME 固定指向这里：内容链接到默认 JDK，`bin` 里是垫片。
    pub fn current_java(&self) -> PathBuf {
        self.root.join("current/java")
    }
    pub fn journal(&self) -> PathBuf {
        self.root.join("journal")
    }
    pub fn quarantine(&self) -> PathBuf {
        self.root.join("quarantine")
    }
    pub fn env_sh(&self) -> PathBuf {
        self.root.join("env.sh")
    }
    pub fn env_fish(&self) -> PathBuf {
        self.root.join("env.fish")
    }
    pub fn state(&self) -> PathBuf {
        self.root.join("state.json")
    }
    pub fn inventory(&self) -> PathBuf {
        self.root.join("inventory.json")
    }
    pub fn config(&self) -> PathBuf {
        self.root.join("config.toml")
    }
    pub fn owns(&self, path: &Path) -> bool {
        path.starts_with(self.shims()) || path.starts_with(self.extras())
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub installs: Vec<Install>,
    /// 各运行时的默认安装，以可执行文件路径标识。
    pub defaults: BTreeMap<Runtime, PathBuf>,
    /// 接管前 `python` 与 `python3` 就不是同一个版本（老系统的 `python` 是 Python 2）。
    pub split_python: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Matching {
    /// 项目写 20.11.0 时，允许用本机已有的 20.19.1；完全没有合适的，用默认版本并提醒。
    #[default]
    Compatible,
    /// 必须一字不差，没有就报错。
    Exact,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    #[serde(rename = "match")]
    pub matching: Matching,
    /// 下载镜像；缺省走官方源。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub mirror: BTreeMap<Runtime, String>,
}

/// 最近一次全盘扫描的结果，供不重新扫盘的命令复用。
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Inventory {
    pub at: String,
    pub installs: Vec<Install>,
    pub venvs: Vec<PathBuf>,
    pub projects: Vec<PathBuf>,
}

pub struct Ctx {
    pub home: PathBuf,
    pub layout: Layout,
    pub config: Config,
    pub state: State,
}

impl Ctx {
    pub fn load() -> Result<Self> {
        let home = sys::home_dir().context("找不到当前用户的家目录")?;
        let root = std::env::var_os("CODAMEND_HOME").map(PathBuf::from).or_else(root_of_program);
        let layout = Layout { root: root.unwrap_or_else(|| home.join(".codamend")) };
        let config = match fs::read_to_string(layout.config()) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("配置有误：{}", layout.config().display()))?,
            Err(_) => Config::default(),
        };
        let state = read_json(&layout.state())?.unwrap_or_default();
        Ok(Self { home, layout, config, state })
    }

    /// sudo 会在用户目录里留下 root 所有的文件，那正是要修的乱象之一。
    pub fn refuse_sudo(&self) -> Result<()> {
        if sys::euid() == 0 && sys::uid_of(&self.home).is_some_and(|uid| uid != 0) {
            bail!("请直接以当前用户运行，不要加 sudo：否则会在 {} 里留下 root 所有的文件", self.home.display());
        }
        Ok(())
    }

    /// 改动环境前的统一检查，返回的锁在作用域结束时释放。拿到锁后重读登记表，不会覆盖别人刚写的内容。
    pub fn begin(&mut self) -> Result<fs::File> {
        self.refuse_sudo()?;
        fs::create_dir_all(&self.layout.root).with_context(|| format!("无法创建 {}", self.layout.root.display()))?;
        let lock = sys::lock(&self.layout.root.join("lock"))?.context("另一个 codamend 正在修改环境，请等它结束")?;
        self.state = read_json(&self.layout.state())?.unwrap_or_default();
        Ok(lock)
    }

    pub fn save(&self) -> Result<()> {
        write_json(&self.layout.state(), &self.state)
    }

    pub fn default_of(&self, rt: Runtime) -> Option<&Install> {
        let exe = self.state.defaults.get(&rt)?;
        self.state.installs.iter().find(|i| i.exe == *exe && i.exe.exists())
    }

    pub fn installs_of(&self, rt: Runtime) -> impl Iterator<Item = &Install> {
        self.state.installs.iter().filter(move |i| i.runtime == rt)
    }

    /// 登记安装：同一可执行文件更新原记录，已经消失的顺手清掉。
    ///
    /// 默认版本所在的目录可能随补丁升级而改名（uv、nvm 都是这样），这时换到同一大版本的新目录，
    /// 不能悄悄跳到别的大版本。
    pub fn adopt(&mut self, installs: impl IntoIterator<Item = Install>) {
        for new in installs {
            match self.state.installs.iter_mut().find(|i| i.exe == new.exe) {
                Some(old) => *old = new,
                None => self.state.installs.push(new),
            }
        }
        let State { installs, defaults, .. } = &mut self.state;
        installs.sort_by(|a, b| a.runtime.cmp(&b.runtime).then_with(|| b.version.cmp(&a.version)));
        for (rt, exe) in defaults.iter_mut().filter(|(_, exe)| !exe.exists()) {
            let line = installs.iter().find(|i| i.exe == *exe).map(|i| i.version.line(*rt));
            let mut heirs = installs.iter().filter(|i| i.runtime == *rt && i.eligible() && i.exe.exists());
            if let Some(heir) = heirs.find(|i| Some(i.version.line(*rt)) == line) {
                *exe = heir.exe.clone();
            }
        }
        installs.retain(|i| i.exe.exists());
        defaults.retain(|_, exe| installs.iter().any(|i| i.exe == *exe));
    }

    pub fn inventory(&self) -> Inventory {
        read_json(&self.layout.inventory()).ok().flatten().unwrap_or_default()
    }

    pub fn show(&self, path: &Path) -> String {
        crate::ui::tilde(path, &self.home)
    }
}

/// 通过垫片启动时，程序本体就在数据目录里（`bin/` 或 `current/java/bin/`），不依赖 HOME 是否正确。
fn root_of_program() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors().skip(2).take(3).find(|d| d.join("state.json").is_file()).map(Path::to_owned)
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("{} 内容损坏；删除它后重新运行 codamend scan 可重建", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("无法读取 {}", path.display())),
    }
}

pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    sys::write_file(path, &(serde_json::to_string_pretty(value)? + "\n"))
        .with_context(|| format!("无法写入 {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{Health, Owner, OwnerKind},
        version::Version,
    };

    #[test]
    fn default_follows_patch_upgrades_but_never_jumps_lines() {
        let dir = sys::temp_dir("adopt");
        let make = |v: &str| {
            let exe = dir.join(v).join("bin/node");
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::write(&exe, "").unwrap();
            Install {
                runtime: Runtime::Node,
                version: Version::parse(Runtime::Node, v).unwrap(),
                root: dir.join(v),
                arch: None,
                flavor: None,
                owner: Owner { kind: OwnerKind::Manager, name: "nvm".into(), remove: None },
                health: Health::Ok { notes: Vec::new() },
                size: None,
                mtime: sys::mtime(&exe).unwrap(),
                exe,
            }
        };
        let layout = Layout { root: dir.join("cm") };
        let mut ctx = Ctx { home: dir.clone(), layout, config: Config::default(), state: State::default() };
        let (old, other) = (make("20.1.0"), make("22.0.0"));
        assert!(old.fresh());
        ctx.state.defaults.insert(Runtime::Node, old.exe.clone());
        ctx.adopt([old.clone(), other]);
        fs::remove_dir_all(&old.root).unwrap();
        assert!(!old.fresh());
        ctx.adopt([make("20.2.0")]);
        assert_eq!(ctx.default_of(Runtime::Node).unwrap().version.to_string(), "20.2.0");
        // 同一大版本一个都不剩时，宁可没有默认值，也不擅自换成 22。
        fs::remove_dir_all(dir.join("20.2.0")).unwrap();
        ctx.adopt([]);
        assert!(ctx.default_of(Runtime::Node).is_none() && ctx.state.installs.len() == 1);
        fs::remove_dir_all(dir).unwrap();
    }
}
