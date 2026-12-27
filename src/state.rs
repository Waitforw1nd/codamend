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
    model::{Health, Install, Owner, OwnerKind, Runtime},
    owner,
    resolve::{self, Heir},
    sys,
    version::Version,
};

#[derive(Clone)]
pub struct Layout {
    pub root: PathBuf,
}

impl Layout {
    /// 所有垫片都指向（或硬链接到）这个本体。
    pub fn program(&self) -> PathBuf {
        #[cfg(unix)]
        {
            self.root.join("bin/codamend")
        }
        #[cfg(windows)]
        {
            self.root.join("bin/codamend.exe")
        }
    }
    /// Windows 上给 `pythonw.exe`、`javaw.exe` 使用的无黑窗口图形子系统垫片本体。
    #[allow(dead_code)]
    pub fn windowless_program(&self) -> PathBuf {
        #[cfg(unix)]
        {
            self.program()
        }
        #[cfg(windows)]
        {
            self.root.join("bin/codamendw.exe")
        }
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
    /// 正开着的网页服务：端口和令牌。
    pub fn open(&self) -> PathBuf {
        self.root.join("open.json")
    }
    pub fn overview(&self) -> PathBuf {
        self.root.join("overview.json")
    }
    pub fn config(&self) -> PathBuf {
        self.root.join("config.toml")
    }
    /// 我们自己放命令的地方，里面的程序都是垫片。
    ///
    /// 按真实位置比：旧终端的 PATH 里可能还留着经由链接的写法。最后一段不解开，垫片本身就是链接。
    pub fn owns(&self, path: &Path) -> bool {
        let dir = path.parent().filter(|d| d.is_absolute()).map(sys::real_path);
        let real = dir.zip(path.file_name()).map_or_else(|| path.to_owned(), |(dir, name)| dir.join(name));
        [self.shims(), self.extras(), self.current_java()].iter().any(|own| real.starts_with(own))
    }
}

/// 是不是 codamend 给 JAVA_HOME 准备的目录：里面的 `java` 是垫片，不是一份真的 JDK。
///
/// 按样子认，不和自己的路径比：别的用户也可能装了 codamend，路径里也可能有链接。
pub fn stand_in(java_home: &Path) -> bool {
    java_home.ends_with("current/java")
        && java_home
            .ancestors()
            .nth(2)
            .is_some_and(|root| root.join("bin/codamend").exists() || root.join("bin/codamend.exe").exists())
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
    /// 在某个项目里、但确实是用户要用的，见 `Ctx::vouched`：某一份程序，或者某个管理器的目录。
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub vouched: BTreeSet<PathBuf>,
    /// 用户指定要写清单的文件，不算各家 AI 工具自己的那些。
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub told: BTreeSet<PathBuf>,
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
    /// 是哪一版盘点的。0.1 没有写。
    pub by: String,
    pub installs: Vec<Install>,
    pub venvs: Vec<PathBuf>,
    pub projects: Vec<PathBuf>,
    /// 里面有 `node_modules` 的目录。
    pub modules: Vec<PathBuf>,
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
        let root = std::env::var_os("CODAMEND_HOME").map(PathBuf::from);
        let root = root.or_else(|| root_of(&std::env::current_exe().ok()?));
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

    /// 登记过的这一份是不是真的由用户点过头。
    ///
    /// 0.1 只看路径像不像，会把克隆来的仓库里那份当成 nvm 装的，悄悄登记进来。
    pub fn vouched(&self, i: &Install) -> bool {
        let ours = i.root.starts_with(self.layout.installs());
        let named = |place: &Path| self.state.vouched.contains(place);
        ours || named(&i.exe)
            || owner::ground(&i.root).is_some_and(|dir| named(&dir))
            || !owner::stray(&i.root, &self.home)
    }

    /// 登记过、照现在的规则不该登记的。`seen` 是这次盘点的结果，里面认可了的不算：用户把它放进了 PATH。
    pub fn doubts(&self, seen: &[Install]) -> Vec<&Install> {
        let fine = |i: &Install| seen.iter().any(|s| s.exe == i.exe && s.eligible());
        let used = |i: &Install| i.eligible() || self.state.defaults.get(&i.runtime) == Some(&i.exe);
        self.state.installs.iter().filter(|i| used(i) && i.exe.exists() && !self.vouched(i) && !fine(i)).collect()
    }

    /// 不再拿它来用。记录留着：撤销之后，原来的默认版本还要靠它。
    pub fn disown(&mut self, exe: &Path) {
        for i in self.state.installs.iter_mut().filter(|i| i.exe == exe) {
            i.owner = Owner { kind: OwnerKind::Project, name: "某个项目".into(), remove: None };
            i.health = Health::Unverified;
        }
    }

    /// 只留下信得过的，挑版本来装、来设成默认的时候用。
    pub fn sure(&self) -> Self {
        let list = self.state.installs.iter().filter(|i| self.vouched(i)).cloned().collect();
        self.suppose(list, self.state.defaults.clone())
    }

    /// 登记用户点了名的。在项目里的只认这几份，那个仓库以后带来的不算。
    pub fn pick(&mut self, installs: Vec<Install>) {
        let named: Vec<PathBuf> = installs.iter().filter(|i| !self.vouched(i)).map(|i| i.exe.clone()).collect();
        self.state.vouched.extend(named);
        self.adopt(installs);
    }

    /// 登记安装：同一可执行文件更新原记录，已经消失的顺手清掉。默认的那份没了时，看看该由谁接替。
    ///
    /// 能走到这里的都按现在的规则判断过。
    pub fn adopt(&mut self, installs: impl IntoIterator<Item = Install>) {
        for new in installs {
            // 在项目里却信得过的，多半是用户在用的管理器装的，例如 dotfiles 仓库里的 nvm。记下管理器的目录：
            // 以后它再装的版本，和没有那些变量的终端里，都还要认得。
            if !self.vouched(&new) {
                let dir = owner::ground(&new.root).filter(|_| new.owner.kind == OwnerKind::Manager);
                self.state.vouched.insert(dir.unwrap_or_else(|| new.exe.clone()));
            }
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
        self.state.vouched.retain(|place| place.exists());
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
        let mut last: Inventory = read_json(&self.layout.inventory(), "").ok().flatten().unwrap_or_default();
        // 0.1 会把跟着仓库来的也写成是 nvm 装的。
        if last.by.is_empty() {
            last.installs.retain(|i| !owner::stray(&i.root, &self.home));
        }
        last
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
///
/// 只认自己的：上级目录里碰巧有别的程序的 `state.json`，就会照着那里的配置做事，还会改掉、删掉那里的文件。
/// 谁都能写的目录（如 `/tmp`）里的也不认，那可能是别人放好了等着的。
fn root_of(program: &Path) -> Option<PathBuf> {
    let file = program.file_name()?;
    let is_own_name =
        file == "codamend" || file.eq_ignore_ascii_case("codamend.exe") || file.eq_ignore_ascii_case("codamendw.exe");
    let named = is_own_name && program.parent()?.ends_with("bin");
    let up = if program.parent()?.ends_with("current/java/bin") { 4 } else { 2 };
    let root = program.ancestors().nth(up).filter(|root| (named || up == 4) && sys::is_ours(root))?;
    let text = sys::read_file(&root.join("state.json"))?;
    let text = String::from_utf8_lossy(&text);
    // 坏掉的登记表里可能什么都没有了，那就看垫片是不是指着这个程序。
    let linked =
        || fs::canonicalize(root.join("shims/codamend")).is_ok_and(|p| sys::file_id(&p) == sys::file_id(program));
    let ours = ["\"installs\"", "\"defaults\""].iter().all(|key| text.contains(key)) || linked();
    ours.then(|| root.to_owned())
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
        let dir = sys::real_path(&sys::temp_dir("kept"));
        let (old, new) = (dir.join("python2"), dir.join("python3"));
        [&old, &new].iter().for_each(|p| fs::write(p, "").unwrap());
        let state = |kept: &str| -> State { serde_json::from_str(&format!(r#"{{"split_python":{kept}}}"#)).unwrap() };
        assert_eq!(state("true").split_python.program(&old), Some(old.clone()));
        assert_eq!(state("false").split_python.program(&old), None);
        let old_json = serde_json::to_string(&old).unwrap();
        let list = state(&format!("{{{old_json}:{old_json}}}")).split_python;
        assert_eq!((list.program(&old), list.program(&new)), (Some(old.clone()), None));
        assert_eq!(State::default().split_python.program(&old), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn layout_owns_recognizes_shims_extras_and_current_java_without_verbatim_mismatch() {
        let dir = sys::real_path(&sys::temp_dir("owns"));
        let layout = Layout { root: dir.join(".codamend") };
        fs::create_dir_all(layout.shims()).unwrap();
        fs::create_dir_all(layout.extras()).unwrap();
        fs::create_dir_all(layout.current_java().join("bin")).unwrap();
        assert!(layout.owns(&layout.shims().join("node.exe")));
        assert!(layout.owns(&layout.extras().join("tsc.cmd")));
        assert!(layout.owns(&layout.current_java().join("bin").join("java.exe")));
        assert!(!layout.owns(&dir.join("other").join("node.exe")));
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn only_its_own_directory_is_taken_for_the_data_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fs::canonicalize(sys::temp_dir("root")).unwrap();
        let put = |path: &str, text: &str| {
            fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
            fs::write(dir.join(path), text).unwrap();
        };
        let ours = serde_json::to_string_pretty(&State::default()).unwrap();
        put("home/.codamend/state.json", &ours);
        let root = |program: &str| root_of(&dir.join(program));
        let at = dir.join("home/.codamend");
        assert_eq!(root("home/.codamend/bin/codamend"), Some(at.clone()));
        assert_eq!(root("home/.codamend/current/java/bin/java"), Some(at.clone()));
        // 下载来的那份不在数据目录里，上级目录里有什么都和它无关。
        put("tmp/state.json", &ours);
        for program in ["tmp/tmp.x/codamend-linux-x64", "tmp/tmp.x/codamend", "tmp/bin/codamend-0.2", "tmp/bin/x/y"] {
            assert_eq!(root(program), None, "{program}");
        }
        // 用户把程序放在 ~/bin，家目录里碰巧有别的程序的 state.json。
        put("home/state.json", r#"{"serial": 7, "resources": []}"#);
        assert_eq!(root("home/bin/codamend"), None);
        assert_eq!(root("none/bin/codamend"), None);
        fs::set_permissions(&at, fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(root("home/.codamend/bin/codamend"), None, "谁都能写的目录");
        fs::set_permissions(&at, fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(root("home/.codamend/bin/codamend"), Some(at.clone()), "同组可写是很多系统的默认权限");
        // 0.1.0 只记了这两样；登记表坏掉的，看垫片。
        put("home/.codamend/state.json", r#"{ "installs": [], "defaults": {} }"#);
        assert_eq!(root("home/.codamend/bin/codamend"), Some(at.clone()));
        put("home/.codamend/state.json", "");
        put("home/.codamend/bin/codamend", "");
        assert_eq!(root("home/.codamend/bin/codamend"), None);
        fs::create_dir_all(at.join("shims")).unwrap();
        std::os::unix::fs::symlink("../bin/codamend", at.join("shims/codamend")).unwrap();
        assert_eq!(root("home/.codamend/bin/codamend"), Some(at));
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_inside_a_project_counts_only_after_the_user_chose_it() {
        let dir = fs::canonicalize(sys::temp_dir("vouched")).unwrap();
        fs::create_dir_all(dir.join("work/tool/.git")).unwrap();
        let make = |place: &str| Install::sample(Runtime::Node, "20.1.0", &dir.join(place));
        let mut ctx = Ctx::at(&dir);
        let (inside, outside, own) =
            (make("work/tool/node"), make("tools/node"), make(".codamend/installs/node/20.1.0"));
        // 0.1 登记进来的。
        ctx.state.installs = vec![inside.clone(), outside.clone(), own.clone()];
        assert!(!ctx.vouched(&inside) && ctx.vouched(&outside) && ctx.vouched(&own));
        assert_eq!(ctx.doubts(&[]).len(), 1);
        assert!(ctx.doubts(std::slice::from_ref(&inside)).is_empty(), "这次盘点认可了，说明在 PATH 里");
        assert_eq!(ctx.sure().state.installs.len(), 2);
        fs::create_dir_all(&ctx.layout.root).unwrap();
        for (by, count) in [("", 1), ("0.2.0", 2)] {
            let installs = vec![inside.clone(), outside.clone()];
            let seen = Inventory { by: by.into(), installs, ..Inventory::default() };
            write_json(&ctx.layout.inventory(), &seen).unwrap();
            assert_eq!(ctx.inventory().installs.len(), count, "旧版盘点的，仓库里的不算");
        }
        ctx.disown(&inside.exe);
        assert!(ctx.doubts(&[]).is_empty() && ctx.state.installs.iter().any(|i| i.exe == inside.exe && !i.eligible()));
        ctx.adopt([inside.clone(), outside]);
        assert!(ctx.vouched(&inside));
        assert_eq!(ctx.state.vouched, BTreeSet::from([inside.exe.clone()]), "只记需要记的");
        fs::remove_dir_all(&inside.root).unwrap();
        ctx.adopt([]);
        assert!(ctx.state.vouched.is_empty());
        // dotfiles 仓库里的 nvm：扫描时认可了，它以后再装的也算；用户点名的只算那一份。
        let nvm = |version: &str| {
            let owner = Owner { kind: OwnerKind::Manager, name: "nvm".into(), remove: None };
            Install { owner, ..make(&format!("work/tool/.nvm/versions/node/v{version}")) }
        };
        let [first, second] = ["18.0.1", "20.0.1"].map(nvm);
        ctx.pick(vec![first.clone()]);
        assert!(ctx.vouched(&first) && !ctx.vouched(&second));
        ctx.state.vouched.clear();
        ctx.adopt([first.clone()]);
        assert!(ctx.vouched(&first) && ctx.vouched(&second));
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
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
