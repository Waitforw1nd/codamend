//! 从官方源（或镜像）下载运行时，校验后放进统一目录。

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{IsTerminal, Read, Seek, Write},
    path::Path,
    thread,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    clean, doctor,
    model::{Health, Install, OwnerKind, Runtime},
    scan, shim,
    state::Ctx,
    sys, ui,
    version::{Req, Version},
};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{remove, stage, sweep};

/// Java 的版本信息与校验和始终来自这里，镜像只负责提供文件。
const ADOPTIUM: &str = "https://api.adoptium.net";
/// (运行时, 官方源, 国内镜像)
const SOURCES: [(Runtime, &str, &str); 4] = [
    (Runtime::Node, "https://nodejs.org/dist", "https://npmmirror.com/mirrors/node"),
    (
        Runtime::Python,
        "https://github.com/astral-sh/python-build-standalone/releases/download",
        "https://registry.npmmirror.com/-/binary/python-build-standalone",
    ),
    (Runtime::Java, ADOPTIUM, "https://mirrors.tuna.tsinghua.edu.cn/Adoptium"),
    (Runtime::Go, "https://go.dev/dl", "https://golang.google.cn/dl"),
];

/// 官方目录里没有的 Node，(源, 国内镜像)。这是 Node 项目自己的 unofficial-builds，目录结构与官方一致。
///
/// 用在两种系统上：musl（官方从 22 的后期版本才开始提供），以及 glibc 低于 2.28 的老系统
/// （CentOS 7、Amazon Linux 2、Ubuntu 18.04），官方的 18 及以后在上面启动不了。
const NODE_EXTRA: (&str, &str) = (
    "https://unofficial-builds.nodejs.org/download/release",
    "https://registry.npmmirror.com/-/binary/node-unofficial-builds",
);

pub fn china_mirrors() -> impl Iterator<Item = (Runtime, String)> {
    SOURCES.iter().map(|(rt, _, cn)| (*rt, cn.to_string()))
}

struct Package {
    version: Version,
    url: String,
    sha256: String,
}

/// 停止维护的 Python 只在旧发布里有，这是最后一次带着它们的发布，从新到旧：3.10、3.9、3.8。
const PYTHON_RETIRED: &[&str] = &["20261009", "20251031", "20241002"];

struct Target {
    musl: bool,
    arm: bool,
}

impl Target {
    fn detect() -> Result<Self> {
        let arm = match std::env::consts::ARCH {
            "x86_64" => false,
            "aarch64" => true,
            other => bail!("暂不支持在 {other} 架构上下载，可以自行安装后用 codamend adopt 登记"),
        };
        Ok(Self { musl: sys::is_musl(), arm })
    }
    fn pick(&self, x64: &'static str, arm: &'static str) -> &'static str {
        if self.arm { arm } else { x64 }
    }
}

fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .user_agent(concat!("codamend/", env!("CARGO_PKG_VERSION")))
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_per_read(Some(Duration::from_secs(60)));
    // 测试连的是本机，不能走环境变量里的代理。
    let config = if cfg!(test) { config.proxy(None) } else { config };
    config.build().into()
}

/// 接连失败几次就不再试了。
const TRIES: u32 = 4;

/// 断线、服务器一时忙不过来，等一等再试多半就好。连不上网、没有这个文件，再试也一样，早点告诉用户。
fn passing(e: &ureq::Error) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof};
    match e {
        ureq::Error::StatusCode(code) => *code == 429 || *code >= 500,
        ureq::Error::Io(e) => {
            matches!(e.kind(), BrokenPipe | ConnectionAborted | ConnectionReset | UnexpectedEof)
        }
        _ => false,
    }
}

/// 为什么没有下完，给人看的。
fn cause(e: ureq::Error) -> String {
    match e {
        ureq::Error::StatusCode(code) => format!("源站返回 {code}"),
        ureq::Error::Timeout(_) => "太久没有收到数据".into(),
        e if passing(&e) => "断线了".into(),
        e => e.to_string(),
    }
}

fn pause(failed: u32) {
    thread::sleep(Duration::from_millis(if cfg!(test) { 1 } else { 1000 }) * failed);
}

fn text(url: &str) -> Result<String> {
    let hint = if url.starts_with(ADOPTIUM) {
        "Java 的版本和校验信息只有这一个来源，换镜像也没用，请稍后再试。\n  \
         急用时先用系统的包管理器装 JDK，codamend 会自动认出来"
    } else {
        "连不上时可以换国内镜像：codamend mirror cn"
    };
    let get = || agent().get(url).call()?.body_mut().with_config().limit(64 << 20).read_to_string();
    let mut failed = 0;
    loop {
        #[cfg(windows)]
        anyhow::ensure!(!sys::stopped(), "安装已中断");
        failed += 1;
        match get() {
            Err(e) if failed < TRIES && passing(&e) => pause(failed),
            got => return got.map_err(|e| anyhow!("无法访问 {url}（{e}）\n  {hint}")),
        }
    }
}

/// 在 SHA256SUMS 清单里找某个文件的校验和。
fn checksum(list: &str, file: &str) -> Result<String> {
    list.lines()
        .filter_map(|l| l.split_once(char::is_whitespace))
        .find(|(_, name)| name.trim().trim_start_matches('*') == file)
        .map(|(sum, _)| sum.to_owned())
        .with_context(|| format!("校验清单里没有 {file}"))
}

fn locate(ctx: &Ctx, rt: Runtime, req: &Req, strict: bool) -> Result<Package> {
    locate_for(ctx, rt, req, strict, &Target::detect()?, &text)
}

fn locate_for(
    ctx: &Ctx,
    rt: Runtime,
    req: &Req,
    strict: bool,
    target: &Target,
    get: &dyn Fn(&str) -> Result<String>,
) -> Result<Package> {
    let json = |url: &str| -> Result<Value> {
        serde_json::from_str(&get(url)?).with_context(|| format!("{url} 返回的不是预期内容"))
    };
    let mirror = ctx.config.mirror.get(&rt).map(|m| m.trim_end_matches('/'));
    let official = SOURCES.iter().find(|(r, ..)| *r == rt).map_or("", |(_, url, _)| url);
    let base = mirror.unwrap_or(official);
    let fits = |v: &Version| v.pre.is_none() && req.matches(rt, v, strict);
    let none = || format!("没有符合要求、又能在本机运行的 {} 版本", rt.label());
    match rt {
        Runtime::Node => {
            let arch = target.pick("x64", "arm64");
            let extra = match mirror {
                None => NODE_EXTRA.0,
                Some(m) if china_mirrors().any(|(r, cn)| r == rt && cn == m) => NODE_EXTRA.1,
                Some(m) => m,
            };
            // (源, 平台名, 只要 17 及以前)。老系统上那些官方版照常能用。
            let places = if cfg!(windows) {
                vec![(base, format!("win-{arch}-zip"), false)]
            } else if target.musl {
                vec![(extra, format!("linux-{arch}-musl"), false)]
            } else if sys::glibc().is_some_and(|v| v < (2, 28)) {
                vec![(extra, format!("linux-{arch}-glibc-217"), false), (base, format!("linux-{arch}"), true)]
            } else {
                vec![(base, format!("linux-{arch}"), false)]
            };
            for (base, plat, early) in places {
                let index = json(&format!("{base}/index.json"))?;
                let version = index
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|e| e["files"].as_array().is_some_and(|f| f.iter().any(|x| x == plat.as_str())))
                    // LTS 以在线索引为准，不受内置代号表是否过时影响。
                    .filter(|e| *req != Req::Lts(None) || e["lts"].is_string())
                    .filter_map(|e| Version::parse(rt, e["version"].as_str()?))
                    .filter(|v| v.pre.is_none() && (*req == Req::Lts(None) || fits(v)) && (!early || v.major() < 18))
                    .max();
                let Some(version) = version else { continue };
                // Windows 索引写 win-x64-zip，文件名却是 win-x64.zip。
                let file = if cfg!(windows) {
                    format!("node-v{version}-win-{arch}.zip")
                } else {
                    format!("node-v{version}-{plat}.tar.gz")
                };
                let sums = get(&format!("{base}/v{version}/SHASUMS256.txt"))?;
                let sha256 = checksum(&sums, &file)?;
                return Ok(Package { url: format!("{base}/v{version}/{file}"), sha256, version });
            }
            bail!(none())
        }
        Runtime::Python => {
            let mut latest = None;
            let tag = if mirror.is_some() {
                let list = json(&format!("{base}/"))?;
                let names = list.as_array().into_iter().flatten().filter(|e| e["type"] == "dir");
                names
                    .filter_map(|e| e["name"].as_str())
                    .map(|n| n.trim_end_matches('/'))
                    .filter(|tag| release_date(tag))
                    .max()
                    .context("镜像没有列出 Python 发布日期")?
                    .to_owned()
            } else if cfg!(windows) {
                // 最新清单已经包含发布日期。按它锁定下载地址，不依赖另一个域名的 latest-release.json。
                let sums =
                    get("https://github.com/astral-sh/python-build-standalone/releases/latest/download/SHA256SUMS")?;
                let tag = sums
                    .lines()
                    .filter_map(|l| l.split_once('+')?.1.split_once('-').map(|p| p.0))
                    .find(|tag| release_date(tag))
                    .context("Python 校验清单缺少发布日期")?
                    .to_owned();
                latest = Some(sums);
                tag
            } else {
                const LATEST: &str = "https://raw.githubusercontent.com/astral-sh/python-build-standalone/latest-release/latest-release.json";
                json(LATEST)?["tag"].as_str().unwrap_or_default().to_owned()
            };
            let libc = if target.musl { "musl" } else { "gnu" };
            let mut have = BTreeSet::new();
            // 2024 年的 musl 版不能加载动态库，建不了虚拟环境，也用不了带 C 扩展的包，不如不装。
            let retired = PYTHON_RETIRED.iter().copied().filter(|t| !target.musl || !t.starts_with("2024"));
            for tag in [tag.as_str()].into_iter().chain(retired) {
                let sums = match latest.take().map_or_else(|| get(&format!("{base}/{tag}/SHA256SUMS")), Ok) {
                    Ok(sums) => sums,
                    // 自建的镜像不一定有旧发布。
                    Err(_) if PYTHON_RETIRED.contains(&tag) => continue,
                    Err(e) => return Err(e),
                };
                let arch = target.pick("x86_64", "aarch64");
                let platform = if cfg!(windows) { "pc-windows-msvc".into() } else { format!("unknown-linux-{libc}") };
                let tail = format!("+{tag}-{arch}-{platform}-install_only_stripped.tar.gz");
                let full = format!("+{tag}-{arch}-{platform}-install_only.tar.gz");
                let all = sums.lines().filter_map(|l| {
                    let file = l.split_whitespace().last()?.trim_start_matches('*');
                    let rest = file.strip_prefix("cpython-")?;
                    let v = rest.strip_suffix(&tail).or_else(|| rest.strip_suffix(&full).filter(|_| cfg!(windows)))?;
                    let version = Version::parse(rt, v)?;
                    // 不选自由线程等特殊变体，文件名中的版本字段只认标准数字。
                    (!cfg!(windows) || v == version.to_string()).then_some((version, file))
                });
                let all: BTreeMap<Version, &str> = all.collect();
                if let Some((version, file)) = all.iter().rfind(|(v, _)| fits(v)) {
                    let url = format!("{base}/{tag}/{}", file.replace('+', "%2B"));
                    return Ok(Package { version: version.clone(), url, sha256: checksum(&sums, file)? });
                }
                have.extend(all.into_keys().filter(|v| v.pre.is_none()));
            }
            let have: Vec<String> = have.iter().rev().map(Version::to_string).collect();
            bail!("{}，可以下载的有：{}", none(), have.join("、"))
        }
        Runtime::Java => {
            let info = json(&format!("{ADOPTIUM}/v3/info/available_releases"))?;
            let majors = |key: &str| -> Vec<u64> {
                let mut list: Vec<u64> = info[key].as_array().into_iter().flatten().filter_map(Value::as_u64).collect();
                list.sort_by(|a, b| b.cmp(a));
                list
            };
            // 发布列表只有大版本号，用“该大版本的任意补丁”去匹配约束。
            let list =
                if *req == Req::Lts(None) { majors("available_lts_releases") } else { majors("available_releases") };
            let major = list
                .into_iter()
                .find(|m| match req {
                    Req::Lts(None) | Req::Any => true,
                    Req::Exact(v) => v.major() == *m,
                    Req::Prefix(p) => p.first() == Some(m),
                    other => other.matches(rt, &Version { nums: vec![*m], pre: None }, false),
                })
                .with_context(none)?;
            let os = if cfg!(windows) {
                "windows"
            } else if target.musl {
                "alpine-linux"
            } else {
                "linux"
            };
            let arch = target.pick("x64", "aarch64");
            let query = format!("architecture={arch}&image_type=jdk&os={os}&vendor=eclipse");
            let found = json(&format!("{ADOPTIUM}/v3/assets/latest/{major}/hotspot?{query}"))?;
            let asset = &found[0];
            let package = &asset["binary"]["package"];
            let field = |v: &Value| v.as_str().map(str::to_owned).with_context(none);
            let version = Version::parse(rt, &field(&asset["version"]["openjdk_version"])?).with_context(none)?;
            anyhow::ensure!(
                !matches!(req, Req::Exact(_) | Req::Prefix(_)) || fits(&version),
                "Java {major} 只提供最新的 {version}。不限补丁版本时写 java@{major}"
            );
            let (name, official) = (field(&package["name"])?, field(&package["link"])?);
            #[cfg(windows)]
            windows::check_jdk(major, arch, &version, &name, &official)?;
            // 下载地址和校验和出自同一个接口，它被人动了手脚的话两者会一起变，所以还要认准官方的发布页。
            anyhow::ensure!(
                official.starts_with("https://github.com/adoptium/"),
                "Adoptium 接口给出的地址不是它自己的发布页，没有下载：{official}"
            );
            // 国内镜像只有 LTS，其余的仍从官方下载。
            let copy = mirror.map(|m| format!("{m}/{major}/jdk/{arch}/{os}/{name}"));
            let url = copy.filter(|url| agent().head(url).call().is_ok()).unwrap_or(official);
            Ok(Package { version, url, sha256: field(&package["checksum"])? })
        }
        Runtime::Go => {
            let index = json(&format!("{base}/?mode=json&include=all"))?;
            let arch = target.pick("amd64", "arm64");
            let os = if cfg!(windows) { "windows" } else { "linux" };
            // 更早的官方版要靠 glibc 启动。
            let runs = |v: &Version| !target.musl || v.nums >= vec![1, 21];
            let (version, file) = index
                .as_array()
                .into_iter()
                .flatten()
                .filter(|e| e["stable"] == true)
                .filter_map(|e| {
                    let v = Version::parse(rt, e["version"].as_str()?)?;
                    let list = e["files"].as_array()?;
                    let file = list.iter().find(|f| {
                        f["os"] == os
                            && f["arch"] == arch
                            && f["kind"] == "archive"
                            && (!cfg!(windows) || f["filename"] == format!("go{v}.windows-{arch}.zip"))
                    })?;
                    (fits(&v) && runs(&v)).then_some((v, file))
                })
                .max_by(|a, b| a.0.cmp(&b.0))
                .with_context(|| {
                    format!("{}{}", none(), if target.musl { "。这个系统用的是 musl，要 Go 1.21 及以后" } else { "" })
                })?;
            let field = |k: &str| file[k].as_str().map(str::to_owned).with_context(none);
            Ok(Package { version, url: format!("{base}/{}", field("filename")?), sha256: field("sha256")? })
        }
    }
}

fn release_date(tag: &str) -> bool {
    tag.len() == 8 && tag.bytes().all(|b| b.is_ascii_digit())
}

/// 没写版本时的默认选择：有长期支持概念的取 LTS，其余取最新稳定版。
pub fn default_req(rt: Runtime) -> Req {
    match rt {
        Runtime::Node | Runtime::Java => Req::Lts(None),
        Runtime::Python | Runtime::Go => Req::Any,
    }
}

/// 本机已有的、功能完整的一份，取最高版本。缺 pip、npm 或编译器的不算。
pub fn present<'a>(ctx: &'a Ctx, rt: Runtime, req: &Req, strict: bool) -> Option<&'a Install> {
    ctx.installs_of(rt).filter(|i| complete(i, rt, req, strict)).max_by(|a, b| a.version.cmp(&b.version))
}

pub fn complete(i: &Install, rt: Runtime, req: &Req, strict: bool) -> bool {
    i.runtime == rt
        && i.eligible()
        && i.exe.exists()
        && (!cfg!(windows) || i.fresh())
        && matches!(&i.health, Health::Ok { notes } if notes.is_empty())
        && !i.flavor.as_deref().is_some_and(|f| f.contains("JRE"))
        && req.matches(rt, &i.version, strict)
}

/// 保证本机有这个版本：已经有就直接用，没有才下载。第二个返回值表示是不是新下载的。
pub fn ensure(ctx: &mut Ctx, rt: Runtime, req: &Req, strict: bool) -> Result<(Install, bool)> {
    #[cfg(windows)]
    let _hold = sys::hold();
    let known = |ctx: &mut Ctx| -> Result<_> {
        let lock = ctx.begin()?;
        // 刚用 nvm、uv 等装好的可能还没登记。
        ctx.adopt(scan::known(ctx, rt, scan::around(ctx)));
        Ok((lock, present(&ctx.sure(), rt, req, strict).cloned()))
    };
    let (mut lock, mut had) = known(ctx)?;
    let install = match &had {
        Some(i) => i.clone(),
        None => {
            // 下载可能要几分钟。这期间让出登记表，别的终端里的命令才不会停下来等。
            drop(lock);
            let busy = "另一个 codamend 正在下载，请等它结束";
            let _alone = sys::lock(&ctx.layout.root.join("install.lock"))?.context(busy)?;
            // 等的时候，别人可能正好把它装上了。
            (lock, had) = known(ctx)?;
            match &had {
                Some(i) => i.clone(),
                None => {
                    drop(lock);
                    #[cfg(unix)]
                    let install = obtain(ctx, rt, req, strict)?;
                    #[cfg(windows)]
                    let install = windows::obtain(ctx, rt, &locate(ctx, rt, req, strict)?)?;
                    lock = ctx.begin()?;
                    install
                }
            }
        }
    };
    let _lock = lock;
    ctx.adopt([install.clone()]);
    #[cfg(unix)]
    set_default(ctx, rt, &install);
    ctx.save()?;
    #[cfg(unix)]
    shim::refresh(ctx)?;
    Ok((install, had.is_none()))
}

#[cfg(unix)]
fn set_default(ctx: &mut Ctx, rt: Runtime, install: &Install) {
    // 一有默认版本就会接管这条命令。用户可能正用着别处的一份，不能换成刚装的。
    let attached = doctor::attached(ctx);
    let default = if ctx.state.defaults.contains_key(&rt) {
        // 默认的那份被卸掉之后，由用户自己选下一个；本机只剩刚装的这份时，没什么可选的。
        let only = ctx.installs_of(rt).filter(|i| i.eligible() && i.exe.exists()).count() == 1;
        (ctx.missing_default(rt).is_some() && (only || !attached)).then(|| install.clone())
    } else if attached {
        crate::rescue::first_default(ctx, rt, install)
    } else {
        // 还没接入时先占个位置，救援时再按各个入口的实际情况定。
        Some(install.clone())
    };
    if let Some(i) = default {
        ctx.state.defaults.insert(rt, i.exe.clone());
        ctx.adopt([i]);
    }
}

#[cfg(unix)]
fn obtain(ctx: &Ctx, rt: Runtime, req: &Req, strict: bool) -> Result<Install> {
    let package = locate(ctx, rt, req, strict)?;
    let dest = ctx.layout.installs().join(rt.id()).join(package.version.to_string());
    let had = dest.exists();
    if !had {
        fetch(ctx, rt, &package, &dest)?;
    }
    let first = scan::first_run(rt, &dest.join("bin").join(rt.command()));
    let found = scan::identify_path(ctx, &dest).into_iter().find(|i| i.runtime == rt);
    let why = match (found, first) {
        (Some(found), _) if found.health.usable() => return Ok(found),
        (Some(_), Err(why)) => why,
        (Some(Install { health: Health::Broken { reason }, .. }), Ok(out)) => {
            missing_library(&out.stderr).unwrap_or(reason)
        }
        _ => "下载的内容与预期不符".into(),
    };
    let name = format!("{} {}", rt.label(), package.version);
    if had {
        // 不是刚下载的，里面可能有用户装的包。
        bail!("{name} 早就在本机，但现在启动不了，没有动它（{}）\n  {why}", ctx.show(&dest));
    }
    let _ = remove(ctx, &dest);
    bail!("{name} 在本机启动不了，已清除下载的文件\n  {why}")
}

/// 启动不了最常见的原因是精简系统缺库：Node 25 起要 libatomic，musl 版要 libstdc++。
#[cfg(unix)]
fn missing_library(stderr: &str) -> Option<String> {
    let error = stderr.lines().next()?.trim();
    let lib = error.split([' ', ':']).find_map(|w| w.split_once(".so."));
    let Some((name, major)) = lib.filter(|(name, _)| ["libatomic", "libstdc++"].contains(name)) else {
        // musl 缺一个库会报出一长串，只有第一行说得清。
        return error.contains("shared librar").then(|| error.to_owned());
    };
    // Debian 和 openSUSE 的包名带着库的版本号，Arch 把这些库放在同一个包里。
    let numbered = format!("{name}{major}");
    let ways = [
        ("apt-get", "install", numbered.as_str()),
        ("zypper", "install", numbered.as_str()),
        ("dnf", "install", name),
        ("yum", "install", name),
        ("apk", "add", name),
        ("xbps-install", "", name),
        ("pacman", "-S", "gcc-libs"),
    ];
    let exists = |tool: &str| ["/usr/bin", "/sbin"].iter().any(|d| Path::new(d).join(tool).exists());
    let how = ways.iter().find(|(tool, ..)| exists(tool)).map_or(String::new(), |(tool, verb, pkg)| {
        let sudo = sys::sudo();
        let verb = if verb.is_empty() { String::new() } else { format!("{verb} ") };
        format!("\n  先装上它，再重新运行刚才的命令：{sudo}{tool} {verb}{pkg}")
    });
    Some(format!("缺少系统库 {name}.so.{major}{how}"))
}

/// 删掉一整个目录。先改名再删：删到一半被打断，剩下的才不会被当成还能用的。
#[cfg(unix)]
pub fn remove(ctx: &Ctx, root: &Path) -> Result<()> {
    let gone = ctx.layout.partial().join(format!("{}-gone", std::process::id()));
    let moved = fs::create_dir_all(ctx.layout.partial()).and_then(|()| fs::rename(root, &gone)).is_ok();
    // 不在同一块磁盘上，只好直接删。
    let place = if moved { &gone } else { root };
    match fs::remove_dir_all(place) {
        Err(e) if place.exists() => Err(e).with_context(|| format!("有些文件删不掉，剩下的在 {}", ctx.show(place))),
        _ => Ok(()),
    }
}

/// 清掉装到一半、删到一半就停了的，例如下载时按了 Ctrl-C。
#[cfg(unix)]
pub fn sweep(ctx: &Ctx) {
    // 0.1.0 放在每种运行时自己的目录里。
    let old = Runtime::ALL.iter().filter_map(|rt| fs::read_dir(ctx.layout.installs().join(rt.id())).ok());
    let old = old.flatten().flatten().map(|e| e.path());
    let old = old.filter(|p| p.file_name().is_some_and(|n| n.as_encoded_bytes().starts_with(b".partial-")));
    let left: Vec<_> = old.chain([ctx.layout.partial()]).filter(|p| p.is_dir()).collect();
    if left.is_empty() {
        return;
    }
    // 拿得到下载用的锁，说明没有谁正在下载。
    let Some(_alone) = sys::lock_now(&ctx.layout.root.join("install.lock")) else { return };
    left.iter().for_each(|dir| _ = fs::remove_dir_all(dir));
}

#[cfg(unix)]
fn fetch(ctx: &Ctx, rt: Runtime, package: &Package, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest.parent().context("目标目录无效")?)?;
    // 全部就绪后再改名放过去，中途失败不留残骸。
    let work = ctx.layout.partial().join(std::process::id().to_string());
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work)?;
    let result = (|| {
        let archive = work.join("archive.tar.gz");
        fetch_verified(ctx, rt, package, &archive)?;
        let out = work.join("out");
        let file = fs::File::open(&archive)?;
        tar::Archive::new(flate2::read::GzDecoder::new(std::io::BufReader::new(file)))
            .unpack(&out)
            .context("解压失败")?;
        // 官方压缩包都只有一个顶层目录。
        let tops: Vec<_> = fs::read_dir(&out)?.flatten().map(|e| e.path()).collect();
        let [top] = tops.as_slice() else { bail!("压缩包结构与预期不符") };
        fs::rename(top, dest).with_context(|| format!("无法放入 {}", dest.display()))
    })();
    let _ = fs::remove_dir_all(&work);
    result
}

fn fetch_verified(ctx: &Ctx, rt: Runtime, package: &Package, archive: &Path) -> Result<()> {
    let label = format!("{} {}", rt.label(), package.version);
    anyhow::ensure!(
        package.sha256.len() == 64 && package.sha256.bytes().all(|c| c.is_ascii_hexdigit()),
        "{label} 的 SHA-256 校验信息不完整，没有下载"
    );
    let actual = download(&package.url, archive, &label).map_err(|e| match e.downcast::<Cut>() {
        Ok(cut) if ctx.config.mirror.contains_key(&rt) => anyhow!("{cut}，请稍后再试"),
        Ok(cut) => anyhow!("{cut}，请稍后再试，或者换国内镜像：codamend mirror cn"),
        Err(e) => e,
    })?;
    if !actual.eq_ignore_ascii_case(&package.sha256) {
        bail!("{label} 校验和不符，已丢弃\n  应为 {}\n  实际 {actual}", package.sha256);
    }
    Ok(())
}

/// 下载时一再断线。
#[derive(Debug)]
struct Cut(String);

impl std::fmt::Display for Cut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Cut {}

/// 下载，返回 SHA-256。
fn download(url: &str, file: &Path, label: &str) -> Result<String> {
    let mut part = Partial { label, out: fs::File::create(file)?, hash: Sha256::new(), done: 0 };
    let (mut failed, mut best) = (0, 0);
    while let Some(why) = part.pull(url)? {
        // 又下来一大截才断的，说明这条路走得通，重新数。
        if part.done > best + (8 << 20) {
            (failed, best) = (0, part.done);
        }
        failed += 1;
        if failed == TRIES {
            bail!(Cut(format!("下载 {label} 一再中断（{why}）")));
        }
        eprintln!("下载 {label}：{why}，已有 {}，接着下", ui::human(part.done));
        pause(failed);
    }
    Ok(part.hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// 下到一半的文件。断了从断的地方接着下：一份 JDK 有两百兆，每次从头来，网络不好的地方永远下不完。
struct Partial<'a> {
    label: &'a str,
    out: fs::File,
    hash: Sha256,
    done: u64,
}

impl Partial<'_> {
    fn restart(&mut self) -> Result<()> {
        self.out.set_len(0)?;
        self.out.rewind()?;
        (self.hash, self.done) = (Sha256::new(), 0);
        Ok(())
    }

    /// 下完返回 None，断了返回原因。
    fn pull(&mut self, url: &str) -> Result<Option<String>> {
        let from = self.done;
        let mut ask = agent().get(url);
        if from > 0 {
            ask = ask.header("range", format!("bytes={from}-"));
        }
        let response = match ask.call() {
            Ok(response) => response,
            Err(e) if passing(&e) => return Ok(Some(cause(e))),
            // 刚才还能下。不肯从中间给的，从头来；别的多半是网络断了，还没有恢复。
            Err(e) if from > 0 => {
                if matches!(e, ureq::Error::StatusCode(_)) {
                    self.restart()?;
                }
                return Ok(Some(cause(e)));
            }
            Err(e) => return Err(e).with_context(|| format!("无法下载 {url}")),
        };
        let range = response.headers().get("content-range").and_then(|v| v.to_str().ok()).unwrap_or_default();
        if from > 0 && !range.starts_with(&format!("bytes {from}-")) {
            self.restart()?;
            // 200 给的是整个文件，照收；206 给的不是要的那一段，不能要。
            if response.status() == 206 {
                return Ok(Some("源站给错了位置".into()));
            }
        }
        let total = response.body().content_length().map(|n| n + self.done);
        let mut reader = response.into_body().into_reader();
        let mut buf = vec![0u8; 256 << 10];
        let mut shown = self.done;
        let live = std::io::stderr().is_terminal();
        let why = loop {
            #[cfg(windows)]
            anyhow::ensure!(!sys::stopped(), "安装已中断");
            let n = match reader.read(&mut buf) {
                Ok(0) => break total.filter(|t| self.done < *t).map(|_| "断线了".into()),
                Ok(n) => n,
                Err(e) => break Some(cause(e.into())),
            };
            self.hash.update(&buf[..n]);
            self.out.write_all(&buf[..n])?;
            self.done += n as u64;
            if live && self.done - shown > 1 << 20 {
                shown = self.done;
                let percent = total.map_or(String::new(), |t| format!("  {}%", shown * 100 / t.max(1)));
                eprint!("\r下载 {}  {}{percent}   ", self.label, ui::human(shown));
            }
        };
        if live {
            eprint!("\r\x1b[K");
        }
        Ok(why)
    }
}

/// 只删除自己下载的；别人装的给出对应的卸载命令。
///
/// 谁在用它，和 `clean` 用同一套判断。要全盘查找、逐个启动 shell，需要几秒钟，查完才加锁。
pub fn uninstall(ctx: &mut Ctx, rt: Runtime, req: &Req) -> Result<(Install, BTreeSet<String>)> {
    let mut fit = ctx.installs_of(rt).filter(|i| req.matches(rt, &i.version, true)).cloned().collect::<Vec<_>>();
    fit.sort_by_key(|i| i.owner.kind != OwnerKind::Managed);
    let install = fit.into_iter().next().context("没有登记过这个版本")?;
    let (spec, name) = (install.spec(), &install.owner.name);
    let managed = install.owner.kind == OwnerKind::Managed;
    let command = install.uninstaller(&ctx.state.installs);
    if !managed && command.is_none() {
        bail!("{spec} 由 {name} 管理，请用原来的方式卸载");
    }
    if doctor::defaults(ctx).get(&rt) == Some(&install.exe) {
        bail!("{spec} 正是当前默认版本，先切换再卸载：codamend use {}@<其他版本>", rt.id());
    }
    let facts = doctor::gather(ctx, &doctor::Gather { full: true, ..Default::default() });
    let used = clean::Used::gather(ctx, &facts);
    let users: Vec<String> = used.all(&install).iter().cloned().chain(clean::projects(ctx, &facts, &install)).collect();
    if !users.is_empty() {
        let list = users.iter().map(|who| format!("\n  {who}")).collect::<String>();
        bail!("还有别处在用 {spec}，卸载后它们就坏了。确认不要了，先处理掉它们：{list}");
    }
    if let Some(first) = used.blind.first() {
        bail!("看不到 {first} 用的是哪个版本，不能确定 {spec} 没人用。先处理它：codamend doctor");
    }
    if clean::in_use(&install.root) {
        bail!("{spec} 正在运行，先结束使用它的程序");
    }
    if let Some(command) = command.filter(|_| !managed) {
        let was = if used.was(&install) {
            "接管之前终端用的就是它，撤销接管之后又要靠它。"
        } else {
            ""
        };
        bail!("{spec} 由 {name} 管理。{was}确认不要了就运行：{command}");
    }
    let _lock = ctx.begin()?;
    let inside = clean::packages(&install);
    remove(ctx, &install.root)?;
    ctx.adopt([]);
    ctx.save()?;
    shim::refresh(ctx)?;
    Ok((install, inside))
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn reads_both_checksum_layouts() {
        let list = "aa11  node-v1.tar.gz\nbb22 *node-v1.zip\n";
        assert_eq!(checksum(list, "node-v1.tar.gz").unwrap(), "aa11");
        assert_eq!(checksum(list, "node-v1.zip").unwrap(), "bb22");
        assert!(checksum(list, "node-v1").is_err());
    }

    /// 依次用这些回答应付每一次连接，返回网址和收到的各个请求。
    pub(super) fn serve(answers: &[&str]) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/a.tar.gz", listener.local_addr().unwrap());
        let answers: Vec<String> = answers.iter().map(|a| a.replace('\n', "\r\n")).collect();
        let work = move || {
            let answer = |text: String| {
                let (mut client, _) = listener.accept().unwrap();
                let (mut asked, mut buf) = (String::new(), [0u8; 4096]);
                while !asked.contains("\r\n\r\n") {
                    let n = client.read(&mut buf).unwrap();
                    asked += &String::from_utf8_lossy(&buf[..n]);
                }
                client.write_all(text.as_bytes()).unwrap();
                asked.to_lowercase()
            };
            answers.into_iter().map(answer).collect()
        };
        (url, thread::spawn(work))
    }

    const HALF: &str = "HTTP/1.1 200 OK\nContent-Length: 10\n\nhello";
    const WHOLE: &str = "HTTP/1.1 200 OK\nContent-Length: 10\n\nhelloworld";
    const BUSY: &str = "HTTP/1.1 503 Busy\nContent-Length: 0\n\n";

    #[test]
    fn a_broken_download_goes_on_from_where_it_stopped() {
        let dir = sys::temp_dir("download");
        let file = dir.join("a");
        let want: String = Sha256::digest("helloworld").iter().map(|b| format!("{b:02x}")).collect();
        let rest = "HTTP/1.1 206 Partial\nContent-Range: bytes 5-9/10\nContent-Length: 5\n\nworld";
        let wrong = "HTTP/1.1 206 Partial\nContent-Range: bytes 0-9/10\nContent-Length: 10\n\nhelloworld";
        let refused = "HTTP/1.1 403 No\nContent-Length: 0\n\n";
        // (每次的回答，每次要的是不是中间那段)
        let cases: [(&[&str], &[bool]); 5] = [
            (&[HALF, rest], &[false, true]),
            (&[HALF, BUSY, rest], &[false, true, true]),
            // 不会从中间给的源。
            (&[HALF, WHOLE], &[false, true]),
            (&[HALF, refused, WHOLE], &[false, true, false]),
            (&[HALF, wrong, WHOLE], &[false, true, false]),
        ];
        for (answers, ranged) in cases {
            let (url, server) = serve(answers);
            assert_eq!(download(&url, &file, "测试").unwrap(), want, "{answers:?}");
            assert_eq!(fs::read_to_string(&file).unwrap(), "helloworld", "{answers:?}");
            let asked: Vec<bool> = server.join().unwrap().iter().map(|a| a.contains("range: bytes=5-")).collect();
            assert_eq!(asked, ranged, "{answers:?}");
        }
        // 一直断，试几次就停；没有这个文件，马上就说。
        let (url, server) = serve(&[HALF, BUSY, BUSY, BUSY]);
        let why = download(&url, &file, "测试").unwrap_err();
        assert!(why.to_string().contains("一再中断（源站返回 503）") && why.is::<Cut>(), "{why}");
        assert_eq!(server.join().unwrap().len(), TRIES as usize);
        let (url, server) = serve(&["HTTP/1.1 404 Gone\nContent-Length: 0\n\n"]);
        assert!(format!("{:#}", download(&url, &file, "测试").unwrap_err()).contains("404"));
        assert_eq!(server.join().unwrap().len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_list_is_asked_for_again_when_the_server_is_busy() {
        let (url, server) = serve(&[BUSY, HALF, WHOLE]);
        assert_eq!(text(&url).unwrap(), "helloworld");
        assert_eq!(server.join().unwrap().len(), 3);
        let (url, server) = serve(&["HTTP/1.1 404 Gone\nContent-Length: 0\n\n"]);
        assert!(text(&url).unwrap_err().to_string().contains("404"));
        assert_eq!(server.join().unwrap().len(), 1);
    }
}
