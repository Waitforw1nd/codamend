//! 决定某个目录里该用哪一份运行时。

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::Value;

use crate::{
    model::{Install, Runtime},
    owner::{self, Env},
    project::{self, Pin},
    state::{Ctx, Matching},
    sys,
    version::{Req, Version},
};

pub enum Why {
    /// 环境变量临时指定，附变量名。
    Override(String),
    /// 当前终端里明确切换过，附切换方式。
    Session(&'static str),
    /// PATH 里写成相对路径的目录，跟着当前目录走，排在前面。
    Nearby(PathBuf),
    /// 全局命令行工具，用装它的那个版本。
    Global,
    /// 命令名里写了版本，如 python3.12。
    Named,
    /// 由某个版本的全局包提供。
    Package,
    Project(Pin),
    Default,
    /// 没有默认版本，或默认的那份已经不在了，取最高版本。
    Highest,
}

pub struct Choice<'a> {
    pub install: &'a Install,
    pub why: Why,
}

/// 没有任何声明时，`Miss::source` 写这个。
pub const BY_DEFAULT: &str = "默认设置";

/// 有明确要求但本机没有满足的版本。
pub struct Miss {
    pub runtime: Runtime,
    pub wanted: String,
    pub source: String,
    pub have: Vec<String>,
}

pub fn override_var(rt: Runtime) -> String {
    format!("CODAMEND_{}", rt.id().to_uppercase())
}

pub fn choose<'a>(ctx: &'a Ctx, rt: Runtime, cwd: &Path) -> Result<Choice<'a>, Miss> {
    let miss = |wanted: &str, source: String| Miss {
        runtime: rt,
        wanted: wanted.to_owned(),
        source,
        have: ctx.installs_of(rt).map(|i| i.version.to_string()).collect(),
    };
    let var = override_var(rt);
    if let Ok(raw) = std::env::var(&var)
        && !raw.is_empty()
    {
        let hit = Req::parse(rt, &raw).and_then(|req| pick(ctx, rt, &req, true));
        return hit.map(|install| Choice { install, why: Why::Override(var.clone()) }).ok_or_else(|| miss(&raw, var));
    }
    if let Some(pin) = project::find(rt, cwd, &ctx.home) {
        return match fit(ctx, rt, &pin) {
            Some(install) => Ok(Choice { install, why: Why::Project(pin) }),
            None => Err(miss(&pin.raw, pin.file.display().to_string())),
        };
    }
    if let Some(install) = ctx.default_of(rt) {
        return Ok(Choice { install, why: Why::Default });
    }
    best(ctx, rt, &Req::Any)
        .map(|install| Choice { install, why: Why::Highest })
        .ok_or_else(|| miss("任意版本", BY_DEFAULT.into()))
}

/// 项目声明在本机落到哪一份。
pub fn fit<'a>(ctx: &'a Ctx, rt: Runtime, pin: &Pin) -> Option<&'a Install> {
    let lenient = ctx.config.matching == Matching::Compatible;
    best(ctx, rt, &pin.req)
        .or_else(|| best(ctx, rt, pin.fallback.as_ref()?))
        // 没有合适的也不拦着：接管之前，这里跑的就是默认版本，不能让原本能用的命令用不了。由垫片负责提醒。
        .or_else(|| lenient.then(|| best(ctx, rt, &Req::Any))?)
}

/// 按版本要求选，是否一字不差由配置决定。
pub fn best<'a>(ctx: &'a Ctx, rt: Runtime, req: &Req) -> Option<&'a Install> {
    pick(ctx, rt, req, ctx.config.matching == Matching::Exact)
}

/// 默认版本已经满足要求就沿用它，避免同一台机器上无谓地分散到多个版本；否则取最高的。
/// `lts/*` 例外：它的意思是最新的 LTS，默认版本是早已过期的 LTS 时不能算数。
///
/// 用户亲手写的版本号要用 `strict`：点名 20.11.0，就不能给 20.19.1。
pub fn pick<'a>(ctx: &'a Ctx, rt: Runtime, req: &Req, strict: bool) -> Option<&'a Install> {
    let default = ctx.default_of(rt).filter(|_| *req != Req::Lts(None));
    default.filter(|i| i.eligible() && req.matches(rt, &i.version, strict)).or_else(|| highest(ctx, rt, req, strict))
}

/// 符合要求的最高版本，不管默认是哪个。完整的 JDK 优先于只能运行、不能编译的 JRE。
pub fn highest<'a>(ctx: &'a Ctx, rt: Runtime, req: &Req, strict: bool) -> Option<&'a Install> {
    let fits = |i: &&Install| i.eligible() && i.exe.exists() && req.matches(rt, &i.version, strict);
    let jdk = |i: &Install| !i.flavor.as_deref().is_some_and(|f| f.contains("JRE"));
    ctx.installs_of(rt).filter(fits).max_by(|a, b| jdk(a).cmp(&jdk(b)).then_with(|| a.version.cmp(&b.version)))
}

/// 没有项目声明时用哪一份：默认版本；它不在了就先用最高的顶上，好过命令整个消失。
pub fn standing(ctx: &Ctx, rt: Runtime) -> Option<&Install> {
    ctx.default_of(rt).or_else(|| ctx.missing_default(rt).and_then(|_| best(ctx, rt, &Req::Any)))
}

/// 每个版本放在以版本命名的目录里的管理器：全局用哪个写在文件里，当前终端用哪个写在环境变量里。
pub struct Shelf {
    pub runtime: Runtime,
    pub manager: &'static str,
    /// 在当前终端切换版本的变量。
    pub switch: &'static str,
    /// 在根目录里放各个版本的位置。
    versions: &'static str,
}

const fn shelf(runtime: Runtime, manager: &'static str, switch: &'static str, versions: &'static str) -> Shelf {
    Shelf { runtime, manager, switch, versions }
}

pub const SHELVES: &[Shelf] = &[
    shelf(Runtime::Node, "nodenv", "NODENV_VERSION", "versions"),
    shelf(Runtime::Node, "asdf", "ASDF_NODEJS_VERSION", "installs/nodejs"),
    shelf(Runtime::Node, "mise", "MISE_NODE_VERSION", "installs/node"),
    shelf(Runtime::Node, "proto", "PROTO_NODE_VERSION", "tools/node"),
    shelf(Runtime::Python, "pyenv", "PYENV_VERSION", "versions"),
    shelf(Runtime::Python, "asdf", "ASDF_PYTHON_VERSION", "installs/python"),
    shelf(Runtime::Python, "mise", "MISE_PYTHON_VERSION", "installs/python"),
    shelf(Runtime::Java, "jenv", "JENV_VERSION", "versions"),
    shelf(Runtime::Java, "asdf", "ASDF_JAVA_VERSION", "installs/java"),
    shelf(Runtime::Java, "mise", "MISE_JAVA_VERSION", "installs/java"),
    shelf(Runtime::Go, "goenv", "GOENV_VERSION", "versions"),
    shelf(Runtime::Go, "gvm", "gvm_go_name", "gos"),
    shelf(Runtime::Go, "asdf", "ASDF_GOLANG_VERSION", "installs/golang"),
    shelf(Runtime::Go, "mise", "MISE_GO_VERSION", "installs/go"),
];

impl Shelf {
    /// 某个版本的命令可能在的目录。asdf 把整个 Go 放在下一层的 go 目录里。
    pub fn bins(&self, root: &Path, version: &str) -> [PathBuf; 2] {
        let dir = root.join(self.versions).join(version);
        [dir.join("bin"), dir.join("go/bin")]
    }

    /// 全局用的版本，和目录同名。
    fn global(&self, root: &Path, home: &Path) -> Option<String> {
        let rt = self.runtime;
        let pin = match self.manager {
            "asdf" => project::tool_versions(rt, home),
            "mise" => project::mise_file(rt, &home.join(".config/mise"), "config.toml"),
            "proto" => project::proto(rt, root),
            "gvm" => {
                let text = fs::read_to_string(root.join("environments/default")).ok()?;
                return Some(text.split_once("gvm_go_name=\"")?.1.split('"').next()?.to_owned());
            }
            _ => return Some(fs::read_to_string(root.join("version")).ok()?.split_whitespace().next()?.to_owned()),
        };
        pin.map(|pin| pin.raw)
    }
}

/// 旧的版本管理器里设好的版本。
pub struct Preset {
    /// 那个管理器自己的目录。
    pub dir: PathBuf,
    pub install: Install,
    pub why: String,
}

/// 从旧管理器的设置里读出用户选的是哪个，靠前的更可信。
///
/// PATH 被后面的语句冲掉、nvm 写成懒加载函数时，命令不在 PATH 里，但设置还写着。
pub fn presets(env: Env, home: &Path, rt: Runtime, usable: &[&Install]) -> Vec<Preset> {
    let root = |name: &str| owner::home_of(name, env, home);
    let at = |dir: &Path, bin: PathBuf, why: &str| {
        let exe = fs::canonicalize(bin.join(rt.command())).ok()?;
        let install = (*usable.iter().find(|i| i.exe == exe)?).clone();
        Some(Preset { dir: sys::real_path(dir), install, why: why.to_owned() })
    };
    let mut found = match rt {
        Runtime::Node => {
            let (nvm, fnm, volta) = (root("nvm"), root("fnm"), root("volta"));
            // nvm 的默认别名可能写成 20 或 lts/*，在它自己装的版本里挑。
            let alias = || {
                let req = Req::parse(rt, fs::read_to_string(nvm.join("alias/default")).ok()?.trim())?;
                let dir = fs::canonicalize(nvm.join("versions/node")).ok()?;
                let mine = usable.iter().filter(|i| i.root.starts_with(&dir) && req.matches(rt, &i.version, false));
                let install = (*mine.max_by(|a, b| a.version.cmp(&b.version))?).clone();
                Some(Preset { dir: sys::real_path(&nvm), install, why: "nvm 的默认版本".into() })
            };
            let pinned = || {
                let text = fs::read_to_string(volta.join("tools/user/platform.json")).ok()?;
                let doc: Value = serde_json::from_str(&text).ok()?;
                let version = doc.pointer("/node/runtime")?.as_str()?;
                at(&volta, volta.join("tools/image/node").join(version).join("bin"), "volta 的默认版本")
            };
            let current = env("NVM_BIN").unwrap_or_else(|| nvm.join("current/bin"));
            vec![
                at(&nvm, current, "nvm 当前选的版本"),
                at(&fnm, fnm.join("aliases/default/bin"), "fnm 的默认版本"),
                alias(),
                pinned(),
            ]
        }
        Runtime::Java => {
            let sdkman = root("sdk");
            let current = sdkman.join("candidates/java/current");
            let chosen = env("JAVA_HOME").unwrap_or_else(|| current.clone());
            vec![
                at(&chosen, chosen.join("bin"), "取自 JAVA_HOME"),
                at(&sdkman, current.join("bin"), "SDKMAN 的默认版本"),
            ]
        }
        _ => Vec::new(),
    };
    for shelf in SHELVES.iter().filter(|s| s.runtime == rt) {
        let root = root(shelf.manager);
        let bins = shelf.global(&root, home).map(|version| shelf.bins(&root, &version));
        let why = format!("{} 的全局版本", shelf.manager);
        found.push(bins.into_iter().flatten().find_map(|bin| at(&root, bin, &why)));
    }
    found.into_iter().flatten().collect()
}

/// 根目录在 `manager` 的那个管理器里设好的版本。
///
/// 代理和 cron 里没有 NVM_DIR 这样的变量，停用之后终端里也没有，所以根目录照它管着的安装推算。
/// `nvm use` 和 JAVA_HOME 只管一个终端，不能当成全局的默认。
pub fn presets_in(manager: &Path, home: &Path, rt: Runtime, usable: &[&Install]) -> Vec<Preset> {
    let env = |name: &str| (!["NVM_BIN", "JAVA_HOME"].contains(&name)).then(|| manager.to_owned());
    let mut found = presets(&env, home, rt, usable);
    found.retain(|p| p.dir == manager && p.install.root.starts_with(manager));
    found
}

/// 接替已经不在了的默认版本。
pub struct Heir {
    pub install: Install,
    /// 它的来历。同一处的补丁升级没有什么可说的，是空的。
    pub why: Option<String>,
}

/// 默认的那份不在了，由谁接替；`version` 是它原来的版本。
///
/// 依次看：同一个来源里同一大版本的（uv、nvm 的目录以补丁版本命名，升级就会改名）；同一个来源现在用的
/// （系统升级之后的 `/usr/bin/python3`、换过版本的 conda、`brew upgrade` 之后的、旧管理器新设的默认）；
/// 最后是别处同一大版本的。都没有就不替用户决定。
pub fn heir(ctx: &Ctx, rt: Runtime, lost: &Path, version: Option<&Version>) -> Option<Heir> {
    let usable: Vec<&Install> = ctx.installs_of(rt).filter(|i| i.eligible() && i.exe.exists()).collect();
    let same_line = |i: &&&Install| version.is_some_and(|v| i.version.line(rt) == v.line(rt));
    let root = rt.root_from_exe(lost)?;
    let system = |root: &Path| root.starts_with("/usr") && !root.starts_with("/usr/local");
    let source = |root: &Path| match owner::territory(root, &ctx.layout.root) {
        None if system(root) => Some("/usr".into()),
        None => Some(root.to_owned()),
        found => found,
    };
    let home = source(&root)?;
    if let Some(i) = usable.iter().filter(same_line).find(|i| source(&i.root).as_ref() == Some(&home)) {
        return Some(Heir { install: (*i).clone(), why: None });
    }
    // 同一个目录里现在叫这个名字的；系统和 Homebrew 另有固定的入口。
    let mut now = vec![lost.with_file_name(rt.exe_name())];
    if system(&root) {
        now.push(Path::new("/usr/bin").join(rt.command()));
    }
    if let Some((prefix, formula)) = lost.to_str().and_then(|p| p.split_once("/Cellar/")) {
        let formula = formula.split('/').next().unwrap_or_default();
        now.extend(
            [format!("{prefix}/opt/{formula}/bin/"), format!("{prefix}/bin/")].map(|d| PathBuf::from(d + rt.command())),
        );
    }
    let mut real = now.iter().filter(|path| path.exists()).map(|path| sys::real_path(path));
    if let Some(i) = real.find_map(|exe| usable.iter().find(|i| sys::real_path(&i.exe) == exe)) {
        return Some(Heir { install: (*i).clone(), why: Some("同一处现在的".into()) });
    }
    if let Some(p) = presets_in(&home, &ctx.home, rt, &usable).into_iter().next() {
        return Some(Heir { install: p.install, why: Some(format!(" {}", p.why)) });
    }
    let other = usable.iter().find(same_line)?;
    Some(Heir { install: (*other).clone(), why: Some(format!("另一份同系列的（{}）", ctx.show(&other.root))) })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    #[cfg(unix)]
    fn write(home: &Path, path: &str, text: &str) {
        fs::create_dir_all(home.join(path).parent().unwrap()).unwrap();
        fs::write(home.join(path), text).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn each_manager_names_the_version_that_replaces_a_lost_default() {
        use Runtime::*;
        let home = fs::canonicalize(sys::temp_dir("presets")).unwrap();
        // (运行时, 还在的那份, 版本, 卸掉的那份, 说法)
        let cases = [
            (Node, ".nvm/versions/node/v18.20.8", "18.20.8", ".nvm/versions/node/v20.1.0", "nvm 的默认版本"),
            (
                Node,
                ".local/share/fnm/node-versions/v16.20.2/installation",
                "16.20.2",
                ".local/share/fnm/x",
                "fnm 的默认版本",
            ),
            (Node, ".volta/tools/image/node/14.1.0", "14.1.0", ".volta/tools/image/node/12.1.0", "volta 的默认版本"),
            (Node, ".nodenv/versions/22.1.0", "22.1.0", ".nodenv/versions/24.1.0", "nodenv 的全局版本"),
            (Node, ".local/share/mise/installs/node/26.1.0", "26.1.0", ".local/share/mise/x", "mise 的全局版本"),
            (Python, ".pyenv/versions/3.11.9", "3.11.9", ".pyenv/versions/3.12.1", "pyenv 的全局版本"),
            (Python, ".asdf/installs/python/3.9.1", "3.9.1", ".asdf/installs/python/3.8.1", "asdf 的全局版本"),
            (Java, ".sdkman/candidates/java/21-tem", "21.0.1", ".sdkman/candidates/java/17-tem", "SDKMAN 的默认版本"),
            (Go, ".goenv/versions/1.22.1", "1.22.1", ".goenv/versions/1.21.1", "goenv 的全局版本"),
            (Go, ".gvm/gos/go1.20.1", "1.20.1", ".gvm/gos/go1.19", "gvm 的全局版本"),
        ];
        let installs: Vec<Install> =
            cases.iter().map(|(rt, at, v, ..)| Install::sample(*rt, v, &home.join(at))).collect();
        write(&home, ".nvm/alias/default", "18\n");
        write(&home, ".volta/tools/user/platform.json", r#"{"node":{"runtime":"14.1.0","npm":null}}"#);
        write(&home, ".nodenv/version", "22.1.0\n");
        write(&home, ".config/mise/config.toml", "[tools]\nnode = \"26.1.0\"\n");
        write(&home, ".pyenv/version", "3.11.9\n");
        write(&home, ".tool-versions", "python 3.9.1\n");
        write(&home, ".goenv/version", "1.22.1\n");
        write(&home, ".gvm/environments/default", "export gvm_go_name; gvm_go_name=\"go1.20.1\"\n");
        fs::create_dir_all(home.join(".local/share/fnm/aliases")).unwrap();
        symlink(&installs[1].root, home.join(".local/share/fnm/aliases/default")).unwrap();
        symlink("21-tem", home.join(".sdkman/candidates/java/current")).unwrap();
        for ((rt, _, version, lost, why), install) in cases.iter().zip(&installs) {
            let usable: Vec<&Install> = installs.iter().filter(|i| i.runtime == *rt).collect();
            let lost = home.join(lost).join("bin").join(rt.command());
            let found = presets(&|_| None, &home, *rt, &usable);
            let heir = found.into_iter().find(|p| lost.starts_with(&p.dir)).unwrap();
            assert_eq!((heir.install.exe.as_path(), heir.why.as_str()), (install.exe.as_path(), *why), "{version}");
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_lost_default_is_replaced_from_the_same_place_first() {
        use Runtime::Python;
        let home = sys::real_path(&sys::temp_dir("heir"));
        let version = |v: &str| Version::parse(Python, v).unwrap();
        let mut ctx = Ctx::at(&home);
        let uv = Install::sample(Python, "3.11.9", &home.join(".local/share/uv/python/cpython-3.11.9"));
        let conda = Install::sample(Python, "3.13.1", &home.join("miniforge3"));
        ctx.adopt([uv.clone(), conda.clone()]);
        // conda 里的 Python 换了小版本：接着用 conda 的，而不是别处同为 3.11 的那份。
        let lost = Python.exe_candidates(&home.join("miniforge3"))[0].with_file_name(if cfg!(windows) {
            "python311.exe"
        } else {
            "python3.11"
        });
        let found = heir(&ctx, Python, &lost, Some(&version("3.11.2"))).unwrap();
        assert_eq!((sys::real_path(&found.install.exe), found.why.as_deref()), (conda.exe, Some("同一处现在的")));
        // uv 的补丁升级，悄悄跟上。
        let lost = Python.exe_candidates(&home.join(".local/share/uv/python/cpython-3.11.2"))[0].clone();
        let found = heir(&ctx, Python, &lost, Some(&version("3.11.2"))).unwrap();
        assert_eq!((&found.install.exe, found.why), (&uv.exe, None));
        // 原来的地方什么都不剩：同一大版本的可以顶上，但要说一声；没有就不替用户决定。
        let lost = Python.exe_candidates(&home.join("opt/python"))[0].clone();
        let found = heir(&ctx, Python, &lost, Some(&version("3.11.2"))).unwrap();
        assert!(found.install.exe == uv.exe && found.why.is_some_and(|why| why.contains("uv")));
        assert!(heir(&ctx, Python, &lost, Some(&version("3.8.1"))).is_none());
        fs::remove_dir_all(home).unwrap();
    }
}
