//! 判断一份工具链是谁装的。
//!
//! 归属决定处置方式：别人装的东西只登记、不搬动，要删也交给原来的工具删。

use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{
    model::{Install, Owner, OwnerKind, Runtime},
    sys, ui,
    version::Version,
};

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

/// 环境变量从哪里读。
pub type Env<'a> = &'a dyn Fn(&str) -> Option<PathBuf>;

/// 管理器的根目录：环境变量指定的，或默认的位置。
pub fn home_of(name: &str, env: Env, home: &Path) -> PathBuf {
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
const TEMP: &[&str] = &["/tmp/", "/var/tmp/", "/Downloads/", "/下载/", "/.cache/", "/.Trash", "/Trash/"];
const PROJECT_MARKS: &[&str] =
    &[".git", "package.json", "pyproject.toml", "requirements.txt", "pom.xml", "build.gradle", "Cargo.toml", "go.mod"];

/// 判断归属所需的周边信息。
#[derive(Clone, Copy)]
pub struct Place<'a> {
    pub managed: &'a Path,
    pub home: &'a Path,
    /// 用户有没有亲自把它放进 PATH。
    pub on_path: bool,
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

fn keeper(root: &Path) -> Option<Keeper> {
    let path = format!("{}/", root.display());
    let first = |text: &str| text.split('/').next().unwrap_or_default().to_owned();
    let usual = MANAGERS.iter().find_map(|(mark, name, remove)| {
        let (before, after) = path.split_once(mark)?;
        let (dirs, _) = mark.rsplit_once('/')?;
        let ground = format!("{before}/{}", first(&mark[1..])).into();
        Some(Keeper { ground, shelf: format!("{before}{dirs}").into(), dir: first(after), name, remove })
    });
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
    usual.or_else(renamed)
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
    let (name, rest) = command.split_once(' ')?;
    if ["codamend", "rm"].contains(&name) {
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

pub fn classify(rt: Runtime, version: &Version, root: &Path, place: Place) -> Owner {
    let Place { managed, home, on_path } = place;
    let path = format!("{}/", root.display());
    let own = |kind, name: &str| Owner { kind, name: name.to_owned(), remove: None };
    // 普通用户把同事的目录放进 PATH 是自愿的；root 不行，那等于让别人随时能换掉 root 要执行的程序。
    if (!on_path || sys::euid() == 0)
        && let Some(user) = sys::other_user(root, on_path)
    {
        return own(OwnerKind::Other, &format!("用户 {user}"));
    }
    if root.starts_with(managed) {
        let remove = Some(format!("codamend uninstall {}@{version}", rt.id()));
        return Owner { kind: OwnerKind::Managed, name: "codamend".into(), remove };
    }
    // golang.org/dl 只装在自己的家目录里，别处同名的目录不是它的，不能拿它的命令去删。
    let its_place = |k: &Keeper| k.name != "golang.org/dl" || root.starts_with(home.join("sdk"));
    if let Some(k) = keeper(root).filter(its_place) {
        let remove = k.remove.replace("{v}", &version.to_string()).replace("{dir}", &k.dir);
        return Owner { remove: (!remove.is_empty()).then_some(remove), ..own(OwnerKind::Manager, k.name) };
    }
    // 新版 pnpm 放在全局的 node 是它自己的垫片，和它在同一个目录里。
    if root.join("bin/.pnpm-shim-v1-node-target").exists() {
        return own(OwnerKind::Manager, "pnpm");
    }
    if BUNDLED.iter().any(|m| path.contains(m)) {
        return own(OwnerKind::Bundled, "应用自带");
    }
    if root.join("conda-meta").is_dir() {
        if let Some((_, env)) = path.trim_end_matches('/').split_once("/envs/") {
            // 装了几套 conda 时环境会重名，用路径指明是哪一个。
            let remove = Some(format!("conda env remove -y -p {}", sys::quote(root)));
            return Owner { remove, ..own(OwnerKind::Project, &format!("conda 环境 {env}")) };
        }
        return own(OwnerKind::Manager, "conda");
    }
    if root == Path::new("/usr") || (root.starts_with("/usr") && !root.starts_with("/usr/local")) {
        let tool = [("dpkg", "apt"), ("rpm", "rpm"), ("pacman", "pacman"), ("apk", "apk")]
            .iter()
            .find(|(bin, _)| Path::new("/usr/bin").join(bin).exists() || Path::new("/sbin").join(bin).exists())
            .map_or("系统", |(_, name)| name);
        return own(OwnerKind::System, tool);
    }
    if is_temp(root) {
        return own(OwnerKind::Temp, "临时目录");
    }
    let project = root
        .ancestors()
        .skip(1)
        .take_while(|a| *a != home && a.components().count() > 2)
        .find(|a| PROJECT_MARKS.iter().any(|m| a.join(m).exists()));
    if let Some(name) = project.and_then(|p| p.file_name()) {
        return own(OwnerKind::Project, &format!("项目 {}", name.to_string_lossy()));
    }
    if !on_path && (is_hidden(root) || PRIVATE.iter().any(|m| path.contains(m))) {
        return own(OwnerKind::Bundled, "应用自带");
    }
    own(OwnerKind::Standalone, "独立安装")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(on_path: bool) -> Place<'static> {
        Place { managed: Path::new("/home/u/.codamend/installs"), home: Path::new("/home/u"), on_path }
    }
    fn at(rt: Runtime, v: &str, root: &str) -> Owner {
        classify(rt, &Version::parse(rt, v).unwrap(), Path::new(root), place(false))
    }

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
            let owner = classify(rt, &Version::parse(rt, v).unwrap(), &root, Place { home: &home, ..place(false) });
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
    fn uv(home: &Path) -> String {
        let exe = program("uv", Path::new("/nonexistent"), home).unwrap();
        let system = exe.parent().is_some_and(|d| std::env::split_paths(sys::BASE_PATH).any(|p| p == d));
        if system { "uv".into() } else { ui::arg(&exe, home) }
    }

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

    #[test]
    fn copies_inside_a_project_are_not_adoptable() {
        let home = crate::sys::temp_dir("owner");
        let base = home.join("work/app");
        std::fs::create_dir_all(base.join(".tools/node")).unwrap();
        std::fs::write(base.join("package.json"), "{}").unwrap();
        let v = Version::parse(Runtime::Node, "20.1.0").unwrap();
        // 临时目录本身会命中 TEMP，这里只验证项目识别的顺序不会误判为独立安装。
        let place = Place { managed: Path::new("/x"), home: &home, on_path: false };
        let owner = classify(Runtime::Node, &v, &base.join(".tools/node"), place);
        assert!(!owner.adoptable());
        std::fs::remove_dir_all(home).unwrap();
    }
}
