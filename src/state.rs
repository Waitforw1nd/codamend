//! `~/.codamend` 的目录布局、登记表与配置。

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    doctor,
    model::{Install, Runtime},
    resolve::{self, Heir},
    sys,
    version::Version,
};

#[derive(Clone)]
pub struct Layout {
    pub root: PathBuf,
}

impl Layout {
    /// 所有垫片都是指向它的符号链接。
    pub fn program(&self) -> PathBuf {
        self.root.join("bin/codamend")
    }
    /// 垫片，只含运行时自己的命令。
    pub fn shims(&self) -> PathBuf {
        self.root.join("shims")
    }
    /// 写在 PATH 最前面的位置，里面的 `bin` 是指回垫片目录自己的链接。
    ///
    /// pyenv 要从路径里的 `bin` 往上找系统 Python 的根目录，没有 `bin` 就说 `system` 这个版本没有安装。
    pub fn path_entry(&self) -> PathBuf {
        self.shims().join("bin")
    }
    /// 放在 PATH 最后，收纳 `npm i -g` 之类装出来的命令；位置决定了它不可能遮住已有命令。
    pub fn extras(&self) -> PathBuf {
        self.root.join("extras")
    }
    pub fn installs(&self) -> PathBuf {
        self.root.join("installs")
    }
    /// 装到一半、删到一半的都放在这里：和 `installs` 在同一块磁盘上，改个名就能放进去、拿出来。
    pub fn partial(&self) -> PathBuf {
        self.installs().join(".partial")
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
    /// 我们自己放命令的地方，里面的程序都是垫片。
    ///
    /// 按真实位置比：旧终端的 PATH 里可能还留着经由链接的写法。最后一段不解开，垫片本身就是链接。
    pub fn owns(&self, path: &Path) -> bool {
        let dir = path.parent().and_then(|dir| fs::canonicalize(dir).ok());
        let real = dir.zip(path.file_name()).map_or_else(|| path.to_owned(), |(dir, name)| dir.join(name));
        [self.shims(), self.extras(), self.current_java()].iter().any(|own| real.starts_with(own))
    }
}

/// 是不是 codamend 给 JAVA_HOME 准备的目录：里面的 `java` 是垫片，不是一份真的 JDK。
///
/// 按样子认，不和自己的路径比：别的用户也可能装了 codamend，路径里也可能有链接。
pub fn stand_in(java_home: &Path) -> bool {
    java_home.ends_with("current/java")
        && java_home.ancestors().nth(2).is_some_and(|root| root.join("bin/codamend").exists())
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub installs: Vec<Install>,
    /// 各运行时的默认安装，以可执行文件路径标识。那份安装可能已经被别的工具卸掉，见 `Ctx::missing_default`。
    pub defaults: BTreeMap<Runtime, PathBuf>,
    /// 已经不在了的默认安装原来是什么版本。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub lost: BTreeMap<Runtime, Version>,
    /// 上次救援或撤销之后，用户用 `use` 亲自选定过默认版本的运行时。
    pub chosen: BTreeSet<Runtime>,
    /// 接管之前各个入口用的安装。撤销接管之后又要靠它们。
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub before: BTreeSet<PathBuf>,
    pub split_python: Kept,
}

/// 哪些 `python` 照旧用原来的，不跟着 `python3` 走：老系统的 `python` 是 Python 2，很多脚本靠它运行。
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Kept {
    /// v0.1.0 只记了有没有，没有记是哪一个。
    Any(bool),
    /// PATH 里的位置（已解开链接）→ 要运行的程序。经由别家垫片的记的是它背后那一份：
    /// 设成 `system` 的 pyenv 会在 PATH 里往后找，找到的是我们，就没完没了了。
    These(BTreeMap<PathBuf, PathBuf>),
}

impl Default for Kept {
    fn default() -> Self {
        Kept::These(BTreeMap::new())
    }
}

impl Kept {
    /// `next` 是不接管的话会用到的那个 `python`。要保留的话，返回该运行的程序。
    pub fn program(&self, next: &Path) -> Option<PathBuf> {
        match self {
            Kept::Any(any) => any.then(|| next.to_owned()),
            Kept::These(list) => list.get(&sys::real_path(next)).filter(|exe| exe.exists()).cloned(),
        }
    }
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

#[derive(Clone, Default, Serialize, Deserialize)]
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
    pub links: Vec<PathBuf>,
}

pub struct Ctx {
    pub home: PathBuf,
    pub layout: Layout,
    pub config: Config,
    pub state: State,
}

impl State {
    fn read(layout: &Layout) -> Result<Self> {
        let state = read_json(&layout.state(), "删除它，再运行 codamend rescue --apply 重新登记");
        let mut state: Self = state?.unwrap_or_default();
        // v0.1.0 会把给 JAVA_HOME 准备的目录也登记成一份 JDK，选中它，`java` 就会不停地调用自己。
        // 默认版本是它时，换成它背后的那份真的。
        let fake = |exe: &Path| exe.ancestors().nth(2).is_some_and(stand_in);
        let State { installs, defaults, .. } = &mut state;
        if let Some(java) = defaults.get_mut(&Runtime::Java).filter(|exe| fake(exe)) {
            let line = |i: &Install| i.version.line(Runtime::Java);
            let was = installs.iter().find(|i| i.exe == *java).map(line);
            let mut real = installs.iter().filter(|i| i.runtime == Runtime::Java && i.eligible() && !fake(&i.exe));
            if let Some(heir) = real.find(|i| Some(line(i)) == was) {
                *java = heir.exe.clone();
            }
        }
        installs.retain(|i| !fake(&i.exe));
        Ok(state)
    }
}

impl Ctx {
    /// 测试用：家目录在 `home`，还没有任何登记。
    #[cfg(test)]
    pub fn at(home: &Path) -> Self {
        let layout = Layout { root: home.join(".codamend") };
        Ctx { home: home.to_owned(), layout, config: Config::default(), state: State::default() }
    }

    /// 假设登记的是这些，用来推算各个目录会用哪一份。
    pub fn suppose(&self, installs: Vec<Install>, defaults: BTreeMap<Runtime, PathBuf>) -> Self {
        let state = State { installs, defaults, ..State::default() };
        Ctx { home: self.home.clone(), layout: self.layout.clone(), config: self.config.clone(), state }
    }

    pub fn load() -> Result<Self> {
        // 家目录可能是符号链接。盘点和登记的都是真实路径，这里也用真实路径，两边才对得上。
        let home = sys::real_path(&sys::home_dir().context("找不到当前用户的家目录")?);
        let root = std::env::var_os("CODAMEND_HOME").map(PathBuf::from).or_else(root_of_program);
        let layout = Layout { root: sys::real_path(&root.unwrap_or_else(|| home.join(".codamend"))) };
        let config = match fs::read_to_string(layout.config()) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("配置有误：{}", layout.config().display()))?,
            Err(_) => Config::default(),
        };
        let state = State::read(&layout)?;
        Ok(Self { home, layout, config, state })
    }

    /// sudo 会在用户目录里留下 root 所有的文件，那正是要修的乱象之一。
    pub fn refuse_sudo(&self) -> Result<()> {
        if sys::euid() == 0 && sys::uid_of(&self.home).is_some_and(|uid| uid != 0) {
            let home = self.home.display();
            bail!(
                "现在的身份是 root，{home} 却是普通用户的家目录，会在里面留下属于 root 的文件。请直接以那个用户运行，不要加 sudo"
            );
        }
        Ok(())
    }

    /// 改动环境前的统一检查，返回的锁在作用域结束时释放。拿到锁后重读登记表，不会覆盖别人刚写的内容。
    pub fn begin(&mut self) -> Result<fs::File> {
        self.refuse_sudo()?;
        fs::create_dir_all(&self.layout.root).with_context(|| format!("无法创建 {}", self.layout.root.display()))?;
        let lock = sys::lock(&self.layout.root.join("lock"))?.context("另一个 codamend 正在修改环境，请等它结束")?;
        self.state = State::read(&self.layout)?;
        Ok(lock)
    }

    pub fn save(&self) -> Result<()> {
        write_json(&self.layout.state(), &self.state)
    }

    /// 当前终端的 PATH 里有没有垫片。
    pub fn on_path(&self) -> bool {
        let shims = self.layout.shims();
        std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| sys::real_path(&d) == shims))
    }

    pub fn default_of(&self, rt: Runtime) -> Option<&Install> {
        let exe = self.state.defaults.get(&rt)?;
        self.state.installs.iter().find(|i| i.exe == *exe && i.exe.exists())
    }

    /// 设过默认版本，但那一份已经不在了：多半是用原来的管理器卸掉的。返回它原来的位置。
    pub fn missing_default(&self, rt: Runtime) -> Option<&Path> {
        let exe = self.state.defaults.get(&rt)?;
        self.default_of(rt).is_none().then_some(exe.as_path())
    }

    pub fn installs_of(&self, rt: Runtime) -> impl Iterator<Item = &Install> {
        self.state.installs.iter().filter(move |i| i.runtime == rt)
    }

    /// 登记安装：同一可执行文件更新原记录，已经消失的顺手清掉。默认的那份没了时，看看该由谁接替。
    pub fn adopt(&mut self, installs: impl IntoIterator<Item = Install>) {
        for new in installs {
            match self.state.installs.iter_mut().find(|i| i.exe == new.exe) {
                Some(old) => *old = new,
                None => self.state.installs.push(new),
            }
        }
        let State { installs, defaults, lost, .. } = &mut self.state;
        installs.sort_by(|a, b| a.runtime.cmp(&b.runtime).then_with(|| b.version.cmp(&a.version)));
        // 清掉之后就查不到它是哪个版本了，先记下来。
        let gone = |i: &&Install| defaults.get(&i.runtime) == Some(&i.exe) && !i.exe.exists();
        lost.extend(installs.iter().filter(gone).map(|i| (i.runtime, i.version.clone())));
        installs.retain(|i| i.exe.exists());
        for rt in Runtime::ALL {
            let Some(place) = self.missing_default(rt).map(Path::to_owned) else {
                self.state.lost.remove(&rt);
                continue;
            };
            let live = doctor::defaults(self).contains_key(&rt);
            let heir = resolve::heir(self, rt, &place, self.state.lost.get(&rt));
            // 同一处的补丁升级仍然算用户选的那份，其余的都不是他选的。
            if heir.as_ref().is_none_or(|h| h.why.is_some()) {
                self.state.chosen.remove(&rt);
            }
            let Some(heir) = heir else { continue };
            if live {
                self.announce(rt, &place, &heir);
            }
            self.state.defaults.insert(rt, heir.install.exe);
            self.state.lost.remove(&rt);
        }
    }

    fn announce(&self, rt: Runtime, lost: &Path, heir: &Heir) {
        let Some(why) = &heir.why else { return };
        let (id, name, place, version) = (rt.id(), rt.label(), self.show(lost), &heir.install.version);
        eprintln!(
            "codamend: 默认的 {name} 已经不在了（原在 {place}），改用{why} {version}。换别的：codamend use {id}@<版本>"
        );
    }

    /// 重读登记表。诊断时会运行垫片，它们发现安装有变动就会自己更新登记，
    /// 换了默认版本也只说一次，而那时的输出没人看得到，所以在这里替它们说。
    pub fn sync(&mut self) -> Result<()> {
        let old = std::mem::replace(&mut self.state, State::read(&self.layout)?);
        for (rt, place) in old.defaults.iter().filter(|(_, exe)| !exe.exists()) {
            let known = old.installs.iter().find(|i| i.exe == *place).map(|i| &i.version);
            let now = self.state.defaults.get(rt);
            let heir = resolve::heir(self, *rt, place, known.or_else(|| old.lost.get(rt)));
            if let Some(heir) = heir.filter(|h| now == Some(&h.install.exe)) {
                self.announce(*rt, place, &heir);
            }
        }
        Ok(())
    }

    pub fn inventory(&self) -> Inventory {
        read_json(&self.layout.inventory(), "").ok().flatten().unwrap_or_default()
    }

    pub fn show(&self, path: &Path) -> String {
        crate::ui::tilde(path, &self.home)
    }

    /// 写进命令里的路径，能直接照抄。
    pub fn arg(&self, path: &Path) -> String {
        crate::ui::arg(path, &self.home)
    }
}

/// 通过垫片启动时，程序本体就在数据目录里（`bin/` 或 `current/java/bin/`），不依赖 HOME 是否正确。
fn root_of_program() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors().skip(2).take(3).find(|d| d.join("state.json").is_file()).map(Path::to_owned)
}

/// `remedy` 说明文件损坏时怎么办。
pub fn read_json<T: DeserializeOwned>(path: &Path, remedy: &str) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map(Some).with_context(|| format!("{} 内容损坏。{remedy}", path.display()))
        }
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

    #[test]
    fn reads_the_registry_written_by_the_first_release() {
        let dir = fs::canonicalize(sys::temp_dir("kept")).unwrap();
        let (old, new) = (dir.join("python2"), dir.join("python3"));
        [&old, &new].iter().for_each(|p| fs::write(p, "").unwrap());
        let state = |kept: &str| -> State { serde_json::from_str(&format!(r#"{{"split_python":{kept}}}"#)).unwrap() };
        assert_eq!(state("true").split_python.program(&old), Some(old.clone()));
        assert_eq!(state("false").split_python.program(&old), None);
        let list = state(&format!(r#"{{"{0}":"{0}"}}"#, old.display())).split_python;
        assert_eq!((list.program(&old), list.program(&new)), (Some(old.clone()), None));
        assert_eq!(State::default().split_python.program(&old), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn default_follows_patch_upgrades_but_never_jumps_lines() {
        let dir = sys::temp_dir("adopt");
        let make = |v: &str| Install::sample(Runtime::Node, v, &dir.join(v));
        let mut ctx = Ctx::at(&dir);
        let (old, other) = (make("20.1.0"), make("22.0.0"));
        assert!(old.fresh());
        ctx.state.defaults.insert(Runtime::Node, old.exe.clone());
        ctx.adopt([old.clone(), other]);
        fs::remove_dir_all(&old.root).unwrap();
        assert!(!old.fresh());
        ctx.adopt([make("20.2.0")]);
        assert_eq!(ctx.default_of(Runtime::Node).unwrap().version.to_string(), "20.2.0");
        assert!(ctx.state.lost.is_empty());
        // 同一大版本一个都不剩时，不擅自换成 22，但要记得这里少了一份。
        fs::remove_dir_all(dir.join("20.2.0")).unwrap();
        ctx.state.chosen.insert(Runtime::Node);
        ctx.adopt([]);
        assert!(ctx.default_of(Runtime::Node).is_none() && ctx.state.installs.len() == 1);
        assert_eq!(ctx.missing_default(Runtime::Node), Some(dir.join("20.2.0/bin/node").as_path()));
        assert!(ctx.state.chosen.is_empty(), "用户选的那份没了，剩下的不能算他选的");
        assert_eq!(ctx.state.lost[&Runtime::Node].to_string(), "20.2.0");
        // 之后又装回同一个大版本，就接着用它。
        ctx.adopt([make("20.3.0")]);
        assert_eq!(ctx.default_of(Runtime::Node).unwrap().version.to_string(), "20.3.0");
        fs::remove_dir_all(dir).unwrap();
    }
}
