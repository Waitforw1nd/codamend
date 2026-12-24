//! 决定某个目录里该用哪一份运行时。

use std::path::Path;

use crate::{
    model::{Install, Runtime},
    project::{self, Pin},
    state::{Ctx, Matching},
    version::Req,
};

pub enum Why {
    /// 环境变量临时指定，附变量名。
    Override(String),
    /// 当前终端里明确切换过，附切换方式。
    Session(&'static str),
    /// 全局命令行工具，用装它的那个版本。
    Global,
    /// 命令名里写了版本，如 python3.12。
    Named,
    /// 由某个版本的全局包提供。
    Package,
    Project(Pin),
    Default,
    /// 没有默认值，取最高版本。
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
    if let Some(pin) = project::find(rt, cwd) {
        let hit = best(ctx, rt, &pin.req).or_else(|| best(ctx, rt, pin.fallback.as_ref()?));
        // 没有合适的也不拦着：接管之前，这里跑的就是默认版本，不能让原本能用的命令用不了。由垫片负责提醒。
        let lenient = ctx.config.matching == Matching::Compatible;
        let hit = hit.or_else(|| lenient.then(|| best(ctx, rt, &Req::Any))?);
        return match hit {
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

/// 按项目声明选，是否一字不差由配置决定。
pub fn best<'a>(ctx: &'a Ctx, rt: Runtime, req: &Req) -> Option<&'a Install> {
    pick(ctx, rt, req, ctx.config.matching == Matching::Exact)
}

/// 默认版本已经满足要求就沿用它，避免同一台机器上无谓地分散到多个版本；否则取最高的。
/// `lts/*` 例外：它的意思是最新的 LTS，默认版本是早已过期的 LTS 时不能算数。
///
/// 用户亲手写的版本号要用 `strict`：点名 20.11.0，就不能给 20.19.1。
pub fn pick<'a>(ctx: &'a Ctx, rt: Runtime, req: &Req, strict: bool) -> Option<&'a Install> {
    let fits = |i: &&Install| i.eligible() && i.exe.exists() && req.matches(rt, &i.version, strict);
    ctx.default_of(rt).filter(|i| *req != Req::Lts(None) && fits(i)).or_else(|| {
        let jdk = |i: &Install| !i.flavor.as_deref().is_some_and(|f| f.contains("JRE"));
        ctx.installs_of(rt).filter(fits).max_by(|a, b| jdk(a).cmp(&jdk(b)).then_with(|| a.version.cmp(&b.version)))
    })
}
