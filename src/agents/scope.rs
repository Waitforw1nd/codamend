//! 只读的项目视图。不裁剪全局盘点，也不把某个工作目录写进共享规则。
use super::render::{agent_path, clean, program};
use crate::{
    model::{Install, Runtime},
    needs,
    overview::Overview,
    pkgs::{self, Env, Kind},
    project, scan,
    state::{Ctx, Inventory, Matching},
    sys,
    version::Version,
};
use anyhow::{Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

const PROJECTS: usize = 4;
const PACKAGES: usize = 6;

fn local(path: &Path) -> bool {
    path.is_absolute() && scan::readable(path) && {
        #[cfg(windows)]
        {
            sys::is_local_drive_path(path)
        }
        #[cfg(unix)]
        {
            true
        }
    }
}

fn uses(dir: &Path, rt: Runtime) -> bool {
    let names: &[&str] = match rt {
        Runtime::Node => &[
            "package.json",
            "tsconfig.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "package-lock.json",
            ".nvmrc",
            ".node-version",
        ],
        Runtime::Python => {
            &["requirements.txt", "pyproject.toml", "Pipfile", ".python-version", "uv.lock", "poetry.lock"]
        }
        Runtime::Java => &["pom.xml", "build.gradle", "build.gradle.kts", ".java-version"],
        Runtime::Go => &["go.mod", ".go-version"],
    };
    names.iter().any(|f| dir.join(f).is_file())
        || rt == Runtime::Python && scan::VENVS.iter().any(|v| dir.join(v).join("pyvenv.cfg").is_file())
}

fn marked(dir: &Path) -> bool {
    project::is_marked(dir) || Runtime::ALL.into_iter().any(|rt| uses(dir, rt))
}

pub(super) fn roots(home: &Path, paths: &[PathBuf], known: &[PathBuf]) -> Result<(Vec<PathBuf>, bool)> {
    ensure!(paths.len() <= PROJECTS, "一次最多指定 {PROJECTS} 个项目");
    let mut roots = Vec::new();
    for path in paths {
        let path = std::path::absolute(path)?;
        ensure!(local(&path), "请选择本地项目目录");
        let path = sys::real_path(&path);
        ensure!(local(&path) && path.is_dir(), "找不到可用的项目目录");
        if home.starts_with(&path) {
            continue;
        }
        // 工作区本身没有声明时，只看盘点见过的直属子项目，不递归遍历用户目录。
        let mut selected = Vec::new();
        if !marked(&path) {
            let children = known.iter().filter(|p| p.parent() == Some(&path) && local(p) && marked(p));
            selected.extend(children.take(PROJECTS + 1).cloned());
        }
        if selected.is_empty()
            && let Some(dir) = path.ancestors().take_while(|p| !home.starts_with(p)).find(|p| marked(p))
        {
            selected.push(dir.to_owned());
        }
        for dir in selected {
            if !roots.contains(&dir) {
                roots.push(dir);
            }
        }
    }
    let more = roots.len() > PROJECTS;
    roots.truncate(PROJECTS);
    Ok((roots, more))
}

/// 没有项目、也没有显式要求项目视图时，沿用原来的全局入口。
pub fn project_prompt(ctx: &Ctx, paths: &[PathBuf]) -> Result<Option<String>> {
    let last = ctx.inventory();
    let current = [PathBuf::from(".")];
    let (dirs, more) = roots(&ctx.home, if paths.is_empty() { &current } else { paths }, &last.projects)?;
    if dirs.is_empty() && paths.is_empty() {
        return Ok(None);
    }
    let o = Overview::cached(ctx);
    let mut text = format!(
        "未列全，安装前先全局查 `{} have <包名或命令>`。未验证先问用户。按项目声明和锁文件隔离依赖。\n",
        program(ctx, &o)
    );
    if last.by.is_empty() || last.at.is_empty() {
        text.push_str("尚无完整盘点，可先运行 codamend scan。\n");
    }
    if dirs.is_empty() {
        text.push_str("未识别项目声明，请用 --project 指定项目目录或用 agents --global。\n");
        return Ok(Some(text));
    }
    text += &details(ctx, &o, &last, &dirs, more);
    Ok(Some(text))
}

pub(super) fn details(ctx: &Ctx, o: &Overview, last: &Inventory, dirs: &[PathBuf], more: bool) -> String {
    let mut text = String::new();
    // 只拿仍在原位的版本。环境的归属、解释器和包在查询时重新核对，不能沿用缓存的 reusable。
    let mut seen = BTreeSet::new();
    let installs: Vec<_> = ctx
        .state
        .installs
        .iter()
        .chain(&last.installs)
        .filter(|i| local(&i.exe) && i.fresh() && ctx.vouched(i) && seen.insert(&i.exe))
        .cloned()
        .collect();
    let mut envs = Vec::new();
    if dirs.iter().any(|d| uses(d, Runtime::Python) || project::in_dir(Runtime::Python, d).is_some()) {
        let near = dirs.iter().cloned().collect();
        let venvs = scan::known_venvs(ctx, last, &near);
        envs = pkgs::envs(&ctx.home, &venvs, &installs);
    }
    for (n, dir) in dirs.iter().enumerate() {
        let label =
            dir.file_name().and_then(|s| s.to_str()).filter(|s| pkgs::is_name(s) && clean(Path::new(s))).unwrap_or("");
        text += &format!("项目{} {label}\n", n + 1);
        describe(ctx, o, &installs, &envs, dir, &mut text);
    }
    if more {
        text.push_str("仅列前四个子项目，其余请单独指定。\n");
    }
    text
}

pub(super) fn describe(ctx: &Ctx, o: &Overview, installs: &[Install], envs: &[Env], dir: &Path, text: &mut String) {
    let strict = ctx.config.matching == Matching::Exact;
    for rt in Runtime::ALL {
        let pin = project::find(rt, dir, &ctx.home);
        if !uses(dir, rt) && pin.is_none() {
            continue;
        }
        let fits = |v: &Version| pin.as_ref().is_none_or(|p| p.req.matches(rt, v, strict));
        let current = |i: &Install| o.current.get(&rt) == Some(&i.exe);
        let best = installs
            .iter()
            .filter(|i| i.runtime == rt && i.eligible() && fits(&i.version) && clean(&i.exe))
            .max_by_key(|i| (current(i), &i.version));
        if let Some(i) = best {
            let how = if current(i) && !o.uneven.contains_key(rt.command()) {
                rt.command().to_owned()
            } else {
                agent_path(ctx, &i.exe)
            };
            *text += &format!("- {} {} `{how}`\n", rt.label(), i.version);
        } else {
            *text += &format!("- {} 请用 have 核对版本\n", rt.label());
        }
        match rt {
            Runtime::Python => python(ctx, envs, dir, &fits, text),
            Runtime::Node => {
                let modules = dir.join("node_modules");
                let deps = needs::agent_deps(rt, dir);
                // PATH 里没有 npm 时，直接给出同一份 Node 旁边的入口，避免先试错再查询。
                #[cfg(windows)]
                if !deps.is_empty()
                    && !modules.exists()
                    && let Some(node) = best
                    && let Some(npm) = o.aside.get("npm").or_else(|| o.uneven.get("npm"))
                    && *npm == node.exe.with_file_name("npm.cmd")
                    && local(npm)
                    && clean(npm)
                    && npm.is_file()
                    && sys::real_path(npm) == *npm
                    && !crate::git::tracks(npm)
                    && needs::allows_npm(&ctx.home, dir)
                {
                    *text += &format!("- npm `{}`\n", agent_path(ctx, npm));
                }
                let list: Vec<_> = deps
                    .into_iter()
                    .filter_map(|(name, spec)| {
                        let version = pkgs::module(&modules, &name)?;
                        needs::fits(rt, &spec, &version).then(|| format!("`{name}` {version}"))
                    })
                    .take(PACKAGES)
                    .collect();
                if !list.is_empty() {
                    *text += &format!("- 本项目 node_modules：{}\n", list.join("、"));
                }
            }
            _ => {}
        }
    }
}

fn python(ctx: &Ctx, envs: &[Env], dir: &Path, fits: &dyn Fn(&Version) -> bool, text: &mut String) {
    let wants: Vec<_> =
        needs::agent_deps(Runtime::Python, dir).into_iter().map(|(name, spec)| (pkgs::normal(&name), spec)).collect();
    let stored = needs::stored(&ctx.home, envs, dir);
    let mut matches = Vec::new();
    for e in envs {
        if !matches!(e.kind, Kind::Venv | Kind::Conda)
            || !e.reusable
            || e.foreign
            || !Version::parse(Runtime::Python, &e.version).is_some_and(|v| fits(&v))
        {
            continue;
        }
        let Some(exe) = e.exe.as_deref().filter(|p| local(p) && clean(p)) else { continue };
        let own = needs::inside(e, dir) || stored.iter().any(|s| s.root == e.root);
        if !own && wants.is_empty() {
            continue;
        }
        // 先看到的包会遮住系统同名包，不能在版本不合时选到后面那份。
        let mut packages = BTreeMap::new();
        for p in e.usable() {
            packages.entry(pkgs::normal(&p.name)).or_insert(p);
        }
        let mut hits = Vec::new();
        for (key, spec) in &wants {
            if let Some(p) = packages.get(key)
                && pkgs::is_name(&p.name)
                && pkgs::is_version(&p.version)
                && needs::fits(Runtime::Python, spec, &p.version)
            {
                hits.push((key, format!("`{}` {}", p.name, p.version)));
            }
        }
        if own || !hits.is_empty() {
            matches.push((own, exe, hits));
        }
    }
    matches.sort_by_key(|(own, _, hits)| std::cmp::Reverse((*own, hits.len())));
    let mut covered = BTreeSet::new();
    let mut shown = 0;
    for (own, exe, hits) in matches {
        if !own && hits.iter().all(|(key, _)| covered.contains(key)) {
            continue;
        }
        let label = if own { "本项目" } else { "仅一次性任务，勿写入" };
        let list: Vec<_> =
            hits.into_iter().filter_map(|(key, s)| covered.insert(key).then_some(s)).take(PACKAGES).collect();
        *text += &format!("- {label} `{}` {}\n", agent_path(ctx, exe), list.join("、"));
        shown += 1;
        if shown == 2 {
            break;
        }
    }
}
