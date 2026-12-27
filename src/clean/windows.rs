//! Windows 缓存。报告和清理共用一份候选表。命令行拿到的路径只是表中的键，不能决定删哪里。

use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

use anyhow::{Context, ensure};

use super::*;
use crate::win::vars::normalize_win_path;

fn key(path: &Path) -> String {
    normalize_win_path(&path.to_string_lossy())
}

fn inside(path: &Path, dir: &Path) -> bool {
    Path::new(&key(path)).starts_with(key(dir))
}

pub(super) fn processes() -> Option<Vec<(PathBuf, String)>> {
    let snapshot = sys::snapshot_processes().filter(|s| !s.is_empty())?;
    let fixed = sys::local_fixed_drives();
    let mut paths = Vec::new();
    for (pid, _, name) in snapshot {
        if let Some(path) = sys::query_process_image(pid)
            && fixed.iter().any(|drive| path.starts_with(drive))
        {
            paths.push((sys::real_path(&path), format!("{}（进程 {pid}）", name.to_string_lossy())));
        }
    }
    (!paths.is_empty()).then_some(paths)
}

pub(crate) fn running(dir: &Path) -> Option<String> {
    let Some(images) = processes() else { return Some("无法检查正在运行的程序".into()) };
    let root = sys::real_path(dir);
    images.into_iter().find(|(exe, _)| inside(exe, &root)).map(|(_, who)| format!("{who} 正在运行"))
}

impl Used {
    pub fn blocks_dir(&self, dir: &Path) -> Option<String> {
        if let Some(blind) = self.blind.first() {
            return Some(format!("看不到 {blind} 在用什么，暂不清理"));
        }
        let real = sys::real_path(dir);
        let uses = |exe: &Path| inside(exe, dir) || inside(exe, &real);
        if let Some((_, who)) = self.by.iter().find(|(exe, _)| uses(exe)) {
            return Some(format!("{} 正在用这个目录", who.join("、")));
        }
        if self.before.iter().any(|exe| uses(exe)) {
            return Some("撤销接管后还要用这个目录".into());
        }
        if let Some(who) = self.refs.as_ref().and_then(|refs| refs.directory_user(&real, dir)) {
            return Some(format!("{} 引用了这个目录", who.display()));
        }
        None
    }
}

type Spot = (PathBuf, &'static str, Purge);

fn spots(ctx: &Ctx, env: &Vars) -> Vec<Spot> {
    let env_ci = |want: &str| {
        env.iter().find(|(k, v)| k.eq_ignore_ascii_case(want) && !v.trim().is_empty()).map(|(_, v)| v.trim())
    };
    let fixed = sys::local_fixed_drives();
    let local = |path: &Path| {
        fixed.iter().any(|d| path.starts_with(d))
            && !path.components().any(|part| part == std::path::Component::ParentDir)
    };
    let noted = |v: &str| local(Path::new(v)).then(|| sys::noted_path(v)).flatten().filter(|d| local(d));
    let app = |key, fallback| {
        env_ci(key).filter(|s| local(Path::new(s))).map(PathBuf::from).unwrap_or_else(|| ctx.home.join(fallback))
    };
    let local_app = app("LOCALAPPDATA", r"AppData\Local");
    let roaming_app = app("APPDATA", r"AppData\Roaming");
    let mut spots: Vec<Spot> = Vec::new();
    let local_items: &[(&str, &'static str, Purge)] = &[
        (r"npm-cache\_cacache", "npm 下载缓存", Purge::Remove),
        (r"npm-cache\_npx", "npx 下载缓存", Purge::Remove),
        (r"pip\Cache", "pip 下载缓存", Purge::Remove),
        (r"uv\cache", "uv 缓存", Purge::Tool("uv cache prune", "UV_CACHE_DIR")),
        (r"Yarn\Cache", "Yarn 缓存", Purge::Remove),
        (
            r"Yarn\Berry\cache",
            "Yarn Berry 缓存",
            Purge::Ask("使用 .pnp.cjs 的项目清理后须重新运行 yarn install，请先核对"),
        ),
        (r"node-gyp\Cache", "node-gyp 头文件", Purge::Remove),
        ("go-build", "Go 编译缓存", Purge::Remove),
        (r"pnpm\store", "pnpm 仓库", Purge::Linked("pnpm store prune")),
        (r"conda\conda\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"miniforge3\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"miniconda3\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"anaconda3\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"pypoetry\Cache\cache", "Poetry 下载缓存", Purge::Remove),
        (r"pypoetry\Cache\artifacts", "Poetry 构建缓存", Purge::Remove),
    ];
    for (rel, name, how) in local_items {
        spots.push((local_app.join(rel), name, *how));
    }

    if sys::is_real_profile_home(&ctx.home) {
        for drive in &fixed {
            spots.push((drive.join(".pnpm-store"), "pnpm 仓库", Purge::Linked("pnpm store prune")));
        }
    }

    let home_items: &[(&str, &'static str, Purge)] = &[
        (r".bun\install\cache", "Bun 下载缓存", Purge::Remove),
        (r"go\pkg\mod", "Go 模块缓存", Purge::Unlock),
        (r".gradle\caches", "Gradle 缓存", Purge::Remove),
        (r".m2\repository", "Maven 本地仓库", Purge::Ask("其中自己 mvn install 的包无法重新下载，只删确定不要的")),
        (r".conda\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"miniforge3\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"miniconda3\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"anaconda3\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"scoop\cache", "Scoop 下载缓存", Purge::Remove),
    ];
    for (rel, name, how) in home_items {
        spots.push((ctx.home.join(rel), name, *how));
    }

    // 配置里的任意绝对路径不证明那里只存缓存。默认位置先入表，其余只量大小。
    let custom = Purge::Ask("缓存指向自定义位置，可能还存着其他文件，请先核对目录内容");
    let mut record = |k: &str, value: &str| {
        if k.eq_ignore_ascii_case("GOPATH") {
            for gp in sys::path_dirs(value).filter(|p| local(p)) {
                spots.push((gp.join(r"pkg\mod"), "Go 模块缓存", Purge::Unlock));
            }
            return;
        }
        let Some(dir) = noted(value) else { return };
        match k {
            "GOMODCACHE" => spots.push((dir, "Go 模块缓存", custom)),
            "GOCACHE" => spots.push((dir, "Go 编译缓存", custom)),
            "UV_CACHE_DIR" => spots.push((dir, "uv 缓存", custom)),
            "PIP_CACHE_DIR" => spots.push((dir, "pip 下载缓存", custom)),
            "npm_config_cache" => {
                spots.push((dir.join("_cacache"), "npm 下载缓存", custom));
                spots.push((dir.join("_npx"), "npx 下载缓存", custom));
            }
            _ => {}
        }
    };
    for k in ["GOMODCACHE", "GOPATH", "GOCACHE", "UV_CACHE_DIR", "PIP_CACHE_DIR", "npm_config_cache"] {
        if let Some(value) = env_ci(k) {
            record(k, value);
        }
    }
    if let Some(go) = sys::read_text(&roaming_app.join("go/env")) {
        for (k, v) in go.lines().filter_map(|l| l.trim().split_once('=')) {
            if matches!(k, "GOMODCACHE" | "GOPATH" | "GOCACHE") {
                record(k, v.trim().trim_matches('"'));
            }
        }
    }
    if let Some(npm) = sys::read_text(&ctx.home.join(".npmrc")) {
        for v in npm.lines().filter_map(|l| l.trim().strip_prefix("cache=")) {
            record("npm_config_cache", v.trim().trim_matches('"'));
        }
    }
    spots.retain(|(dir, ..)| local(dir) && crate::scan::readable(dir));
    spots
}

/// 不把磁盘根目录、家目录、含有数据目录的父目录或受保护目录当作缓存，连量大小也跳过。
fn location(ctx: &Ctx, dir: &Path) -> Option<PathBuf> {
    let real = sys::strip_verbatim(fs::canonicalize(sys::long_path(dir)).ok()?);
    if !sys::is_local_drive_path(&real)
        || !sys::local_fixed_drives().iter().any(|p| real.starts_with(p))
        || !real.is_dir()
        || !crate::scan::readable(&real)
        || inside(&ctx.home, &real)
        || inside(&ctx.layout.root, &real)
        || inside(&real, &ctx.layout.root)
        || inside(&ctx.home.join("AppData/Local"), &real)
        || inside(&ctx.home.join("AppData/Roaming"), &real)
    {
        return None;
    }
    Some(real)
}

fn names(dir: &Path) -> io::Result<Vec<String>> {
    fs::read_dir(sys::long_path(dir))?
        .map(|file| {
            file?
                .file_name()
                .into_string()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "目录包含无法识别的名称"))
        })
        .collect()
}

// 目录名只是线索。搬家后尤其要确认没有把下载缓存指到源码、家目录或别的仓库。
fn leftover(name: &str) -> bool {
    name.strip_prefix(".codamend-clean-").is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn dedicated(dir: &Path, entries: &[String]) -> bool {
    let numeric =
        |s: &str| !s.is_empty() && s.split('.').all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()));
    let hex = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
    let matches = |name: &str| {
        if leftover(name) {
            true
        } else if dir.ends_with("pip/Cache") {
            matches!(name, "http-v2" | "http" | "wheels" | "selfcheck")
        } else if dir.ends_with("_cacache") {
            ["index-v", "content-v"].iter().any(|prefix| name.strip_prefix(prefix).is_some_and(numeric))
                || name == "tmp"
        } else if dir.ends_with("_npx") {
            name.len() == 16 && hex(name)
        } else if dir.ends_with("Yarn/Cache") || dir.ends_with("pnpm/store") || dir.ends_with(".pnpm-store") {
            name.strip_prefix('v').is_some_and(numeric)
        } else if dir.ends_with("node-gyp/Cache") {
            numeric(name) && dir.join(name).is_dir()
        } else if dir.ends_with("pypoetry/Cache/cache") {
            name == "repositories"
        } else if dir.ends_with("pypoetry/Cache/artifacts") {
            hex(name)
        } else if dir.ends_with(".gradle/caches") {
            numeric(name)
                || name == "CACHEDIR.TAG"
                || ["jars-", "modules-", "journal-", "transforms-", "build-cache-"]
                    .iter()
                    .any(|p| name.strip_prefix(p).is_some_and(numeric))
        } else if dir.ends_with("scoop/cache") {
            name.split('#').count() >= 3
        } else if dir.ends_with(".bun/install/cache") {
            let path = dir.join(name);
            if path.is_file() {
                return name.ends_with(".npm") || name.ends_with(".npmc");
            }
            // 不能把含 @ 的个人目录直接当作包。无法核实的作用域目录和旧格式留给用户。
            let Some((pkg, ver)) = name.rsplit_once('@') else { return false };
            let manifest = path.join("package.json");
            !pkg.is_empty()
                && numeric(ver)
                && sys::real_path(&manifest) == manifest
                && sys::read_text(&manifest)
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .is_some_and(|doc| doc["name"] == pkg && doc["version"] == ver)
        } else if dir.ends_with("go-build") {
            matches!(name, "README" | "trim.txt") || name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit())
        } else if dir.ends_with("pkg/mod") {
            name == "cache" || dir.join(name).is_dir() && (go_module(name) || !name.contains('@') && name.contains('.'))
        } else if dir.ends_with("uv/cache") {
            matches!(name, "CACHEDIR.TAG" | ".gitignore" | ".lock")
                || name.rsplit_once("-v").is_some_and(|(_, v)| numeric(v))
        } else {
            false
        }
    };
    !entries.is_empty() && entries.iter().all(|name| matches(name))
}

/// 能放心清掉的只限这一块，不能让工具根据当前项目的配置换到另一个目录。
enum Action {
    Remove,
    Uv(PathBuf),
}

fn plan(ctx: &Ctx, used: &Used, spot: &Spot, real: &Path) -> Result<Action> {
    let (dir, _, how) = spot;
    if let Purge::Ask(why) = how {
        bail!("{why}");
    }
    if let Some(block) = used.blocks_dir(dir) {
        bail!("先别清空：{block}");
    }
    ensure!(!used.missing_references(), "有任务、服务或配置无法核对，暂不清理");
    let maven = sys::real_path(&ctx.home.join(".m2/repository"));
    ensure!(!inside(real, &maven) && !inside(&maven, real), "不能自动清空 Maven 本地仓库");
    ensure!(sys::is_ours(real), "无法确认这是当前用户独占的缓存");
    let entries = names(real).context("无法核对缓存内容")?;
    ensure!(
        !project::is_marked(real)
            && !entries.iter().any(|n| {
                [".git", "pyvenv.cfg", "conda-meta", "virtualenvs", "node.exe", "python.exe"]
                    .iter()
                    .any(|s| n.eq_ignore_ascii_case(s))
            }),
        "目录中还有项目或运行环境"
    );
    ensure!(dedicated(dir, &entries), "无法确认目录内只存着缓存，先核对其余文件");
    if matches!(how, Purge::Unlock) {
        ensure!(real.join("cache/download").is_dir() || entries.iter().all(|n| leftover(n)), "无法确认 Go 模块缓存");
    }
    match how {
        Purge::Remove => Ok(Action::Remove),
        Purge::Unlock => {
            // 另一份项目会在用到它时才切换到这里，当前终端不一定能看出来。
            for entry in entries.iter().filter(|n| n.eq_ignore_ascii_case("golang.org")) {
                let modules = real.join(entry);
                ensure!(
                    !names(&modules)?.iter().any(|n| n.to_ascii_lowercase().starts_with("toolchain@")),
                    "其中有 Go 自动下载的工具链，请先确认没有项目在用"
                );
            }
            Ok(Action::Remove)
        }
        Purge::Tool("uv cache prune", "UV_CACHE_DIR") => {
            let uv = crate::needs::managed_tool(ctx, "uv").unwrap_or_else(|| sys::tool("uv.exe").get_program().into());
            if uv.is_file() {
                ensure!(
                    !crate::owner::stray(uv.parent().unwrap_or(&uv), &ctx.home) && !crate::git::tracks(&uv),
                    "uv 来源不明"
                );
                Ok(Action::Uv(uv))
            } else {
                Ok(Action::Remove)
            }
        }
        Purge::Linked("pnpm store prune") => {
            ensure!(
                crate::needs::managed_tool(ctx, "pnpm").is_none()
                    && !Path::new(sys::tool("pnpm").get_program()).is_file(),
                "请用 pnpm store prune 整理这个盘的仓库"
            );
            for version in entries.iter().filter(|v| !leftover(v)) {
                let store = real.join(version);
                ensure!(
                    version.strip_prefix('v').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                        && !sys::is_junction(&store)
                        && !store.is_symlink()
                        && !names(&store)?.iter().any(|n| n.eq_ignore_ascii_case("links")),
                    "不能确认 pnpm 项目已与仓库分离，请先核对"
                );
            }
            Ok(Action::Remove)
        }
        Purge::Linked(_) => bail!("conda 环境可能仍链接到这里，暂不自动清理"),
        _ => bail!("先核对缓存内容"),
    }
}

pub fn caches(ctx: &Ctx, used: &Used, env: &Vars, _call: &dyn Fn(&str) -> Option<String>) -> Vec<Cache> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for spot in spots(ctx, env) {
        let (dir, name, _) = &spot;
        let Some(real) = location(ctx, dir) else { continue };
        if !seen.insert(key(&real)) {
            continue;
        }
        let size = pkgs::weigh(&real).own;
        if size <= 50 << 20 {
            continue;
        }
        let (fix, safe) = match plan(ctx, used, &spot, &real) {
            Ok(_) => (format!("codamend clean --cache {}", ctx.arg(dir)), true),
            Err(reason) => (reason.to_string(), false),
        };
        out.push(Cache { dir: dir.clone(), name: (*name).into(), fix, safe, copyable: safe, size });
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.size));
    out
}

/// 先检查是否有人不允许移走缓存。链接只删除目录项，不能为了解除只读而改到外面的硬链接。
fn movable(root: &Path, source: &Path) -> io::Result<()> {
    const DELETE: u32 = 0x10000;
    const BACKUP_SEMANTICS: u32 = 0x02000000;
    const OPEN_REPARSE_POINT: u32 = 0x00200000;
    let mut todo = vec![root.to_owned()];
    while let Some(dir) = todo.pop() {
        for file in fs::read_dir(&dir)? {
            let file = file?;
            let meta = file.metadata()?;
            let child = file.path();
            if meta.file_attributes() & 0x400 == 0 {
                let rel = child.strip_prefix(root).map_err(io::Error::other)?;
                let name = file.file_name();
                let name = name.to_str().ok_or_else(|| io::Error::other("无法识别缓存文件名"))?;
                if source.ends_with("pkg/mod") && meta.is_dir() && go_module(name) && !recorded_module(root, rel) {
                    return Err(io::Error::other(format!("没有对应的 Go 下载记录：{}", rel.display())));
                }
                if [".git", ".hg", ".svn", "pyvenv.cfg", ".env"].iter().any(|s| name.eq_ignore_ascii_case(s))
                    || meta.is_file() && !cache_file(source, rel, name)
                {
                    return Err(io::Error::other(format!("夹有不能确认用途的文件：{}", rel.display())));
                }
            }
            let _handle = fs::File::options()
                .access_mode(DELETE)
                .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
                .open(&child)?;
            if meta.is_dir() && meta.file_attributes() & 0x400 == 0 {
                todo.push(child);
            }
        }
        ensure_not_stopped()?;
    }
    Ok(())
}

fn go_module(name: &str) -> bool {
    let Some((module, version)) = name.rsplit_once("@v") else { return false };
    let mut parts = version.split(['-', '+']).next().unwrap_or_default().split('.');
    !module.is_empty()
        && module.bytes().all(|c| c.is_ascii_alphanumeric() || b"!.-_~".contains(&c))
        && version.bytes().all(|c| c.is_ascii_alphanumeric() || b".+-".contains(&c))
        && (0..3).all(|_| parts.next().is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
        && parts.next().is_none()
}

// 目录名长得像模块还不够。Go 自己解压的模块应有对应的压缩包与校验记录。
fn recorded_module(root: &Path, rel: &Path) -> bool {
    let mut dir = sys::strip_verbatim(root.to_owned());
    let mut path = rel.components();
    while let Some(part) = path.clone().next() {
        if !part.as_os_str().to_str().is_some_and(leftover) {
            break;
        }
        dir.push(part);
        path.next();
    }
    let rel = path.as_path();
    let Some((module, version)) = rel.file_name().and_then(|s| s.to_str()).and_then(|s| s.split_once('@')) else {
        return false;
    };
    let prefix = dir.join("cache/download").join(rel.with_file_name(module)).join("@v");
    let hash = prefix.join(format!("{version}.ziphash"));
    if sys::real_path(&prefix) != sys::strip_verbatim(prefix.clone()) {
        return false;
    }
    let plain = |path: &Path| fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.file_attributes() & 0x400 == 0);
    plain(&prefix.join(format!("{version}.zip")))
        && plain(&hash)
        && sys::read_text(&hash).is_some_and(|text| text.trim().starts_with("h1:") && text.trim().len() == 47)
}

// Go 的 sumdb/tile 用高度、层号、三位一组的编号和可选宽度定位文件。
// 只认规范写法，避免把任意数字文件名当成下载缓存。
fn tile<'a>(mut path: impl Iterator<Item = &'a str>) -> bool {
    fn number(s: &str) -> Option<u64> {
        let n = s.parse::<u64>().ok()?;
        (s == n.to_string() && n <= i64::MAX as u64).then_some(n)
    }
    let Some(height @ 1..=30) = path.next().and_then(number) else { return false };
    if !path.next().is_some_and(|level| level == "data" || number(level).is_some()) {
        return false;
    }
    let mut index = 0u64;
    while let Some(part) = path.next() {
        let digits = part.strip_prefix('x').or_else(|| part.strip_suffix(".p")).unwrap_or(part);
        if digits.len() != 3 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        let Some(next) = digits
            .parse::<u64>()
            .ok()
            .and_then(|n| index.checked_mul(1000)?.checked_add(n))
            .filter(|n| *n <= i64::MAX as u64)
        else {
            return false;
        };
        index = next;
        if part.starts_with('x') {
            if index == 0 {
                return false;
            }
            continue;
        }
        if part.ends_with(".p") && !path.next().and_then(number).is_some_and(|w| w > 0 && w < 1 << height) {
            return false;
        }
        return path.next().is_none();
    }
    false
}

fn cache_file(source: &Path, rel: &Path, name: &str) -> bool {
    let hex = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
    let bucket = rel.iter().filter_map(|s| s.to_str()).find(|s| !leftover(s)).unwrap_or_default();
    if source.ends_with("pip/Cache") {
        return match bucket {
            "http-v2" | "http" => {
                let key = name.strip_suffix(".body").unwrap_or(name);
                key.len() == 56 && hex(key)
            }
            "selfcheck" => hex(name),
            "wheels" => name.ends_with(".whl") || name == "origin.json",
            _ => false,
        };
    }
    if source.ends_with("_cacache") {
        return hex(name) || bucket == "tmp" && name.starts_with("git-clone-");
    }
    if source.ends_with("pkg/mod") {
        let mut dirs =
            rel.parent().into_iter().flat_map(Path::iter).filter_map(|s| s.to_str()).filter(|s| !leftover(s));
        if bucket == "cache" {
            // 只认 Go 下载列表与版本文件。VCS 工作区可能有本地修改，不猜它的用途。
            if dirs.nth(1) != Some("download") {
                return false;
            }
            let mut rest = dirs.peekable();
            if rest.peek() == Some(&"sumdb") {
                return match rest.nth(2) {
                    Some("lookup") => go_module(name),
                    Some("tile") => tile(rest.chain([name])),
                    _ => false,
                };
            }
            if rest.last() != Some("@v") {
                return false;
            }
            return matches!(name, "list" | "list.lock")
                || name.rsplit_once('.').is_some_and(|(version, ext)| {
                    matches!(ext, "zip" | "ziphash" | "info" | "mod" | "lock") && go_module(&format!("pkg@{version}"))
                });
        }
        return dirs.any(go_module);
    }
    if source.ends_with("go-build") {
        return matches!(name, "README" | "trim.txt")
            || name.strip_suffix("-a").or_else(|| name.strip_suffix("-d")).is_some_and(|s| s.len() == 64 && hex(s));
    }
    true
}

fn ensure_not_stopped() -> io::Result<()> {
    if sys::stopped() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "已中断清理"));
    }
    Ok(())
}

/// 把每个顶层目录完整改名后再交给标准库。Windows 的 remove_dir_all 逐层按句柄打开子项，
/// 不跟随重解析点，支持长路径与只读文件，且不会改动其他硬链接的文件属性。
fn empty(real: &Path, source: &Path) -> Result<()> {
    let root = fs::canonicalize(sys::long_path(real))?;
    ensure!(sys::strip_verbatim(root.clone()) == real, "目录已变动，请重新盘点");
    let _pin = fs::File::options().access_mode(0).share_mode(3).custom_flags(0x02000000 | 0x00200000).open(&root)?;
    ensure!(_pin.metadata()?.file_attributes() & 0x400 == 0, "缓存已变成链接，请重新盘点");
    movable(&root, source).context("缓存内容无法核对或正在使用，没有清理")?;
    let entries: Vec<_> = fs::read_dir(&root)?.collect::<io::Result<_>>()?;
    let stage = root.join(format!(".codamend-clean-{}", sys::random()?));
    fs::create_dir(&stage)?;
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for entry in entries {
        let old = entry.path();
        let new = stage.join(entry.file_name());
        if let Err(e) = ensure_not_stopped().and_then(|()| fs::rename(&old, &new)) {
            for (from, to) in moved {
                if !from.exists() {
                    let _ = fs::rename(to, from);
                }
            }
            let _ = fs::remove_dir(&stage);
            return Err(e).context("无法移动缓存，可能有文件正在使用，请稍后重试");
        }
        moved.push((old, new));
    }
    fs::remove_dir_all(&stage).with_context(|| format!("部分文件无法清理，请关闭占用程序后重试：{}", stage.display()))
}

pub fn clear_cache(ctx: &Ctx, facts: &Facts, used: &Used, dir: &Path) -> Result<()> {
    let _hold = sys::hold();
    let spot = spots(ctx, &facts.main().env).into_iter().find(|(path, ..)| path == dir).context("不在缓存清单里")?;
    let real = location(ctx, &spot.0).context("缓存位置已变动，无法确认目标")?;
    let action = plan(ctx, used, &spot, &real)?;
    if let Some(who) = running(&real) {
        bail!("{who}");
    }
    ensure!(
        !facts.scan.venvs.iter().any(|v| inside(v, &real))
            && !facts.scan.installs.iter().any(|i| i.eligible() && inside(&i.exe, &real)),
        "目录里还有运行环境"
    );
    ensure_not_stopped()?;
    match action {
        Action::Remove => empty(&real, dir),
        Action::Uv(uv) => {
            let mut cmd = std::process::Command::new(uv);
            cmd.current_dir(&ctx.home).args(["cache", "prune", "--no-config", "--cache-dir"]).arg(&real);
            let out = sys::capture_within(&mut cmd, std::time::Duration::from_secs(300)).map_err(anyhow::Error::msg)?;
            ensure!(out.ok, "uv 未能清理缓存：{}", out.stderr.trim());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (PathBuf, Ctx) {
        let sandbox = sys::real_path(&sys::temp_dir("sweep"));
        let home = sandbox.join("张 三 [缓存]'s");
        fs::create_dir_all(&home).unwrap();
        (sandbox, Ctx::at(&home))
    }

    #[test]
    fn clear_cache_rechecks_the_exact_candidate_and_use_on_each_call() {
        use crate::{
            probe::{Probe, Probes, Scene, ShellKind},
            scan::Scan,
        };
        let (sandbox, ctx) = fixture();
        let local = ctx.home.join("AppData/Local");
        let dir = local.join("pip/Cache");
        let maven = ctx.home.join(".m2/repository");
        for place in [&dir, &maven] {
            fs::create_dir_all(place.join("http-v2")).unwrap();
            fs::write(place.join("http-v2").join("a".repeat(56)), "payload").unwrap();
        }
        let probe = Probe {
            scene: Scene::Agent,
            shell: ShellKind::PowerShell,
            via: None,
            path: vec![],
            env: Vars::new(),
            errors: vec![],
            shadows: vec![],
            elapsed: Default::default(),
        };
        let facts = Facts {
            scan: Scan {
                installs: vec![],
                venvs: vec![],
                projects: vec![],
                modules: vec![],
                links: vec![],
                odd: 0,
                stats: Default::default(),
                elapsed: Default::default(),
            },
            probes: Probes { ok: vec![probe], blind: vec![] },
            tables: vec![],
            hits: vec![],
            rcs: vec![],
            venvs: vec![],
            dangling: vec![],
            orphans: vec![],
            bins: vec![],
            attached: false,
            unsaved: None,
        };
        let mut used = Used::default();
        used.by.insert(dir.join("http-v2").join("a".repeat(56)), vec!["旧终端".into()]);
        assert!(crate::clean::clear_cache(&ctx, &facts, &used, &dir).is_err());
        used.by.clear();
        assert!(clear_cache(&ctx, &facts, &used, &maven).is_err());
        assert!(clear_cache(&ctx, &facts, &used, &ctx.home).is_err());
        assert!(clear_cache(&ctx, &facts, &used, &dir.join("..")).is_err());
        let extra = dir.join("http-v2/notes.txt");
        fs::write(&extra, "保留").unwrap();
        assert!(clear_cache(&ctx, &facts, &used, &dir).is_err());
        assert!(dir.join("http-v2").join("a".repeat(56)).is_file() && extra.is_file());
        fs::remove_file(extra).unwrap();
        clear_cache(&ctx, &facts, &used, &dir).unwrap();
        assert!(!dir.join("http-v2").join("a".repeat(56)).exists());
        assert!(maven.join("http-v2").join("a".repeat(56)).is_file());
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[test]
    fn directory_use_includes_other_terminals_links_and_unseen_entries() {
        let (sandbox, ctx) = fixture();
        let root = ctx.home.join("tools");
        fs::create_dir_all(&root).unwrap();
        let mut used = Used::default();
        used.by.insert(root.join("python.exe"), vec!["新开终端".into()]);
        assert!(used.blocks_dir(&root).unwrap().contains("新开终端"));
        assert!(used.blocks_dir(&ctx.home.join("tool")).is_none());
        used.by.clear();
        used.before.insert(root.join("python.exe"));
        assert!(used.blocks_dir(&root).unwrap().contains("撤销"));
        used.blind.push("旧终端".into());
        assert!(used.blocks_dir(&ctx.home).unwrap().contains("旧终端"));
        assert!(running(std::env::current_exe().unwrap().parent().unwrap()).is_some());
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[test]
    fn go_tiles_require_the_full_coordinate() {
        for good in ["8/0/x001/002", "8/data/000", "8/1/x001/x000/001.p/255"] {
            assert!(tile(good.split('/')), "{good}");
        }
        for bad in ["2026", "8/0/002/1", "8/0/x000/001", "0/0/001", "31/1/001", "8/0/002.p/256", "8/0/002.p", "8/1/2"] {
            assert!(!tile(bad.split('/')), "{bad}");
        }
    }

    #[test]
    fn no_cleanup_of_manual_store_redirected_documents_or_ambiguous_directories() {
        let (sandbox, ctx) = fixture();
        let docs = ctx.home.join("Documents");
        let maven = ctx.home.join(".m2/repository");
        let pip = ctx.home.join("AppData/Local/pip/Cache");
        for dir in [&docs, &maven, pip.parent().unwrap()] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(docs.join("important.txt"), "保留").unwrap();
        fs::write(maven.join("private.jar"), "保留").unwrap();
        let mut vars = Vars::new();
        vars.insert("PIP_CACHE_DIR".into(), docs.display().to_string());
        let candidates = spots(&ctx, &vars);
        let plan_for = |path: &Path| {
            let spot = candidates.iter().find(|(dir, ..)| dir == path).unwrap();
            let real = location(&ctx, path).unwrap();
            plan(&ctx, &Used::default(), spot, &real)
        };
        assert!(plan_for(&docs).is_err());
        assert!(plan_for(&maven).is_err());
        let bun = ctx.home.join(".bun/install/cache");
        fs::create_dir_all(bun.join("notes@work")).unwrap();
        fs::write(bun.join("notes@work/notes.txt"), "保留").unwrap();
        assert!(plan_for(&bun).is_err());
        let go = ctx.home.join("go/pkg/mod");
        fs::create_dir_all(go.join("cache/download")).unwrap();
        fs::create_dir_all(go.join("notes@work")).unwrap();
        fs::write(go.join("notes@work/notes.txt"), "保留").unwrap();
        assert!(plan_for(&go).is_err());
        assert!(!cache_file(&go, Path::new("notes.com/notes.txt"), "notes.txt"));
        assert!(!cache_file(&go, Path::new("cache/download/notes@work/notes.txt"), "notes.txt"));
        assert!(!cache_file(&go, Path::new("cache/vcs/notes.txt"), "notes.txt"));
        assert!(!go_module("notes@v1.2.3-工作 备份"));
        assert!(!recorded_module(&go, Path::new("notes@v1.2.3")));
        let records = go.join("cache/download/example.org/team/pkg/@v");
        fs::create_dir_all(&records).unwrap();
        fs::write(records.join("v1.2.3.zip"), "zip").unwrap();
        fs::write(records.join("v1.2.3.ziphash"), format!("h1:{}", "X".repeat(44))).unwrap();
        assert!(recorded_module(&sys::long_path(&go), Path::new("example.org/team/pkg@v1.2.3")));
        assert!(cache_file(&go, Path::new("cache/download/sumdb/sum.golang.org/tile/8/0/x001/002"), "002"));
        assert!(!cache_file(&go, Path::new("cache/download/sumdb/sum.golang.org/tile/notes.txt"), "notes.txt"));
        assert!(cache_file(&go, Path::new("cache/download/app/@v/v1.2.3.mod"), "v1.2.3.mod"));
        assert!(cache_file(&go, Path::new("example.org/team/pkg@v1.2.3/src/main.go"), "main.go"));
        assert!(cache_file(&go, Path::new("cache/download/example.org/team/@v/list"), "list"));
        for path in ["AppData/Local/go-build", "AppData/Local/npm-cache/_cacache"] {
            let root = ctx.home.join(path);
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join("notes.txt"), "保留").unwrap();
            assert!(plan_for(&root).is_err());
        }
        let uv = ctx.layout.root.join("tools/uv/Scripts/uv.exe");
        fs::create_dir_all(uv.parent().unwrap()).unwrap();
        fs::write(&uv, "test").unwrap();
        let cache = ctx.home.join("AppData/Local/uv/cache");
        fs::create_dir_all(cache.join("wheels-v5")).unwrap();
        assert!(matches!(plan_for(&cache),Ok(Action::Uv(path)) if path == uv));
        assert!(location(&ctx, &ctx.home).is_none());
        sys::create_junction(&docs, &pip).unwrap();
        assert!(plan_for(&pip).is_err());
        fs::remove_dir(&pip).unwrap();
        sys::create_junction(&maven, &pip).unwrap();
        assert!(plan_for(&pip).is_err());
        fs::remove_dir(&pip).unwrap();
        assert_eq!(sys::read_text(&docs.join("important.txt")).unwrap(), "保留");
        assert_eq!(sys::read_text(&maven.join("private.jar")).unwrap(), "保留");
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[test]
    fn cleanup_keeps_links_and_hardlinked_attributes_and_handles_long_names() {
        let (sandbox, ctx) = fixture();
        let cache = sandbox.join("moved");
        let pip = ctx.home.join("AppData/Local/pip/Cache");
        let bucket = cache.join("http-v2");
        let outside = ctx.home.join("source");
        for dir in [pip.parent().unwrap(), &bucket, &outside] {
            fs::create_dir_all(dir).unwrap();
        }
        sys::create_junction(&cache, &pip).unwrap();
        let project = outside.join("untouched.txt");
        fs::write(&project, "保留").unwrap();
        sys::create_junction(&outside, &bucket.join("link")).unwrap();
        let file = bucket.join("a".repeat(56));
        fs::hard_link(&project, &file).unwrap();
        let mut perms = file.metadata().unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&file, perms.clone()).unwrap();
        let mut deep = bucket.clone();
        for _ in 0..10 {
            deep = deep.join("d".repeat(45));
        }
        fs::create_dir_all(sys::long_path(&deep)).unwrap();
        let long_file = sys::long_path(&deep.join("b".repeat(56)));
        fs::write(&long_file, "read-only").unwrap();
        fs::set_permissions(long_file, perms).unwrap();
        let spot = spots(&ctx, &Vars::new()).into_iter().find(|(dir, ..)| dir == &pip).unwrap();
        assert!(matches!(plan(&ctx, &Used::default(), &spot, &cache), Ok(Action::Remove)));
        empty(&cache, &pip).unwrap();
        assert!(sys::is_junction(&pip));
        assert_eq!(fs::read_dir(&pip).unwrap().count(), 0);
        assert!(project.metadata().unwrap().permissions().readonly());
        assert_eq!(sys::read_text(&project).unwrap(), "保留");
        fs::remove_dir(&pip).unwrap();
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[test]
    fn locked_file_prevents_partial_cleanup() {
        let (sandbox, ctx) = fixture();
        let dir = ctx.home.join("AppData/Local/go-build");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("other"), "1").unwrap();
        fs::write(dir.join("locked"), "2").unwrap();
        let lock = fs::File::options().read(true).share_mode(0).open(dir.join("locked")).unwrap();
        assert!(empty(&dir, Path::new("fixture")).is_err());
        assert!(dir.join("other").is_file() && dir.join("locked").is_file());
        drop(lock);
        empty(&dir, Path::new("fixture")).unwrap();
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
        fs::remove_dir_all(sandbox).unwrap();
    }

    #[test]
    fn editor_and_task_references_protect_virtual_environments() {
        let (sandbox, ctx) = fixture();
        let settings = ctx.home.join("AppData/Roaming/Code/User/settings.json");
        let project = ctx.home.join("app");
        let env = ctx.home.join("env");
        let exe = env.join("Scripts/python.exe");
        for dir in [settings.parent().unwrap(), exe.parent().unwrap(), &project] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(&exe, b"MZ").unwrap();
        fs::write(&settings, serde_json::json!({"python.defaultInterpreterPath":exe}).to_string()).unwrap();
        let gather =
            || Used { refs: Some(Refs::gather(&ctx, &[], std::slice::from_ref(&project), &[])), ..Default::default() };
        assert!(gather().blocks_dir(&env).unwrap().contains("settings.json"));
        fs::remove_file(settings).unwrap();
        let desktop = ctx.home.join("Desktop/history-report.ps1");
        fs::create_dir_all(desktop.parent().unwrap()).unwrap();
        fs::write(&desktop, format!("& {}", ctx.arg(&exe))).unwrap();
        assert!(gather().blocks_dir(&env).unwrap().contains("history-report.ps1"));
        fs::remove_file(desktop).unwrap();
        let vscode = project.join(".vscode/settings.json");
        fs::create_dir_all(vscode.parent().unwrap()).unwrap();
        fs::write(
            &vscode,
            format!("{}{}", " ".repeat(300_000), serde_json::json!({"python.defaultInterpreterPath":exe})),
        )
        .unwrap();
        assert!(gather().blocks_dir(&env).is_some());
        fs::remove_file(vscode).unwrap();
        let task = format!("<Command>{}</Command>", exe.display());
        let bytes: Vec<_> = std::iter::once(0xfeff).chain(task.encode_utf16()).flat_map(u16::to_le_bytes).collect();
        fs::write(project.join("task.xml"), bytes).unwrap();
        assert!(gather().blocks_dir(&env).unwrap().contains("task.xml"));
        fs::remove_file(project.join("task.xml")).unwrap();
        let mut lnk = vec![0u8; 0x4c];
        lnk[0] = 0x4c;
        lnk[20] = 0xa0; // Unicode 参数
        let arg: Vec<_> = exe.to_str().unwrap().encode_utf16().collect();
        lnk.extend((arg.len() as u16).to_le_bytes());
        lnk.extend(arg.iter().flat_map(|c| c.to_le_bytes()));
        fs::write(project.join("start.lnk"), lnk).unwrap();
        assert!(gather().blocks_dir(&env).unwrap().contains("start.lnk"));
        fs::remove_dir_all(sandbox).unwrap();
    }
}
