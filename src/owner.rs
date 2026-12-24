//! 判断一份工具链是谁装的。
//!
//! 归属决定处置方式：别人装的东西只登记、不搬动，要删也交给原来的工具删。

use std::path::Path;

use crate::{
    model::{Owner, OwnerKind, Runtime},
    sys,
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
    ("/.nodenv/versions/", "nodenv", "nodenv uninstall {dir}"),
    ("/n/versions/node/", "n", "n rm {v}"),
    ("/.asdf/installs/nodejs/", "asdf", "asdf uninstall nodejs {dir}"),
    ("/.asdf/installs/python/", "asdf", "asdf uninstall python {dir}"),
    ("/.asdf/installs/java/", "asdf", "asdf uninstall java {dir}"),
    ("/.asdf/installs/golang/", "asdf", "asdf uninstall golang {dir}"),
    ("/mise/installs/node/", "mise", "mise uninstall node@{dir}"),
    ("/mise/installs/python/", "mise", "mise uninstall python@{dir}"),
    ("/mise/installs/java/", "mise", "mise uninstall java@{dir}"),
    ("/mise/installs/go/", "mise", "mise uninstall go@{dir}"),
    ("/.proto/tools/node/", "proto", "proto uninstall node {dir}"),
    ("/.proto/tools/python/", "proto", "proto uninstall python {dir}"),
    ("/.proto/tools/go/", "proto", "proto uninstall go {dir}"),
    ("/.pyenv/versions/", "pyenv", "pyenv uninstall {dir}"),
    ("/uv/python/", "uv", "uv python uninstall {v}"),
    ("/.sdkman/candidates/java/", "SDKMAN", "sdk uninstall java {dir}"),
    ("/.jabba/jdk/", "jabba", "jabba uninstall {dir}"),
    ("/.gvm/gos/", "gvm", "gvm uninstall {dir}"),
    ("/.goenv/versions/", "goenv", "goenv uninstall {dir}"),
    ("/pkg/mod/golang.org/toolchain@", "Go 自动下载", ""),
    ("/sdk/go1", "golang.org/dl", "rm -rf ~/sdk/go1{dir}"),
    ("/.jdks/", "IntelliJ IDEA", ""),
    ("/.gradle/jdks/", "Gradle", ""),
    ("/Cellar/", "Homebrew", ""),
    ("/nix/store/", "Nix", ""),
];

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
    if let Some((mark, name, remove)) = MANAGERS.iter().find(|(mark, ..)| path.contains(mark)) {
        // 版本目录是特征后的第一段；fnm 在它下面还有一层 installation。
        let dir = path.split_once(mark).and_then(|(_, r)| r.split('/').next()).unwrap_or_default();
        let remove = remove.replace("{v}", &version.to_string()).replace("{dir}", dir);
        return Owner { remove: (!remove.is_empty()).then_some(remove), ..own(OwnerKind::Manager, name) };
    }
    if BUNDLED.iter().any(|m| path.contains(m)) {
        return own(OwnerKind::Bundled, "应用自带");
    }
    if root.join("conda-meta").is_dir() {
        if let Some((_, env)) = path.trim_end_matches('/').split_once("/envs/") {
            let remove = Some(format!("conda env remove -n {env}"));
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
    }

    #[test]
    fn private_runtimes_belong_to_their_app_unless_put_on_path() {
        let v = Version::parse(Runtime::Node, "24.0.0").unwrap();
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
