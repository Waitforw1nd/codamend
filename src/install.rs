//! 从官方源（或镜像）下载运行时，校验后放进统一目录。

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{IsTerminal, Read, Write},
    path::Path,
    process::Command,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    model::{Health, Install, OwnerKind, Runtime},
    scan, shim,
    state::Ctx,
    sys, ui,
    version::{Req, Version},
};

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
    ureq::Agent::config_builder()
        .user_agent(concat!("codamend/", env!("CARGO_PKG_VERSION")))
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .build()
        .into()
}

fn text(url: &str) -> Result<String> {
    let hint = if url.starts_with(ADOPTIUM) {
        "Java 的版本和校验信息只有这一个来源，换镜像也没用，请稍后再试。\n  \
         急用时先用系统的包管理器装 JDK，codamend 会自动认出来"
    } else {
        "连不上时可以换国内镜像：codamend mirror cn"
    };
    let mut res = agent().get(url).call().map_err(|e| anyhow!("无法访问 {url}（{e}）\n  {hint}"))?;
    res.body_mut().with_config().limit(64 << 20).read_to_string().with_context(|| format!("读取 {url} 失败"))
}

fn json(url: &str) -> Result<Value> {
    serde_json::from_str(&text(url)?).with_context(|| format!("{url} 返回的不是预期内容"))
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
    let target = Target::detect()?;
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
            let places = if target.musl {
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
                let file = format!("node-v{version}-{plat}.tar.gz");
                let sums = text(&format!("{base}/v{version}/SHASUMS256.txt"))?;
                let sha256 = checksum(&sums, &file)?;
                return Ok(Package { url: format!("{base}/v{version}/{file}"), sha256, version });
            }
            bail!(none())
        }
        Runtime::Python => {
            let tag = if mirror.is_some() {
                let list = json(&format!("{base}/"))?;
                let names = list.as_array().into_iter().flatten().filter(|e| e["type"] == "dir");
                names.filter_map(|e| e["name"].as_str()).max().unwrap_or_default().trim_end_matches('/').to_owned()
            } else {
                const LATEST: &str = "https://raw.githubusercontent.com/astral-sh/python-build-standalone/latest-release/latest-release.json";
                json(LATEST)?["tag"].as_str().unwrap_or_default().to_owned()
            };
            let libc = if target.musl { "musl" } else { "gnu" };
            let mut have = BTreeSet::new();
            // 2024 年的 musl 版不能加载动态库，建不了虚拟环境，也用不了带 C 扩展的包，不如不装。
            let retired = PYTHON_RETIRED.iter().copied().filter(|t| !target.musl || !t.starts_with("2024"));
            for tag in [tag.as_str()].into_iter().chain(retired) {
                let sums = match text(&format!("{base}/{tag}/SHA256SUMS")) {
                    Ok(sums) => sums,
                    // 自建的镜像不一定有旧发布。
                    Err(_) if PYTHON_RETIRED.contains(&tag) => continue,
                    Err(e) => return Err(e),
                };
                let tail = format!(
                    "+{tag}-{}-unknown-linux-{libc}-install_only_stripped.tar.gz",
                    target.pick("x86_64", "aarch64")
                );
                let all = sums.lines().filter_map(|l| {
                    let file = l.split_whitespace().last()?;
                    let v = file.strip_prefix("cpython-")?.strip_suffix(&tail)?;
                    Some((Version::parse(rt, v)?, file))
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
            let (os, arch) = (if target.musl { "alpine-linux" } else { "linux" }, target.pick("x64", "aarch64"));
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
                    let file =
                        list.iter().find(|f| f["os"] == "linux" && f["arch"] == arch && f["kind"] == "archive")?;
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

/// 没写版本时的默认选择：有长期支持概念的取 LTS，其余取最新稳定版。
pub fn default_req(rt: Runtime) -> Req {
    match rt {
        Runtime::Node | Runtime::Java => Req::Lts(None),
        Runtime::Python | Runtime::Go => Req::Any,
    }
}

/// 本机已有的、功能完整的一份，取最高版本。缺 pip、npm 或编译器的不算。
pub fn present<'a>(ctx: &'a Ctx, rt: Runtime, req: &Req, strict: bool) -> Option<&'a Install> {
    let whole = |i: &Install| {
        matches!(&i.health, Health::Ok { notes } if notes.is_empty())
            && !i.flavor.as_deref().is_some_and(|f| f.contains("JRE"))
    };
    ctx.installs_of(rt)
        .filter(|i| i.eligible() && i.exe.exists() && whole(i) && req.matches(rt, &i.version, strict))
        .max_by(|a, b| a.version.cmp(&b.version))
}

/// 保证本机有这个版本：已经有就直接用，没有才下载。第二个返回值表示是不是新下载的。
pub fn ensure(ctx: &mut Ctx, rt: Runtime, req: &Req, strict: bool) -> Result<(Install, bool)> {
    let _lock = ctx.begin()?;
    // 刚用 nvm、uv 等装好的可能还没登记。
    ctx.adopt(scan::known(ctx, rt));
    let had = present(ctx, rt, req, strict).cloned();
    let install = match &had {
        Some(i) => i.clone(),
        None => obtain(ctx, rt, req, strict)?,
    };
    ctx.adopt([install.clone()]);
    ctx.state.defaults.entry(rt).or_insert_with(|| install.exe.clone());
    ctx.save()?;
    shim::refresh(ctx)?;
    Ok((install, had.is_none()))
}

fn obtain(ctx: &Ctx, rt: Runtime, req: &Req, strict: bool) -> Result<Install> {
    let package = locate(ctx, rt, req, strict)?;
    let dest = ctx.layout.installs().join(rt.id()).join(package.version.to_string());
    if !dest.exists() {
        fetch(rt, &package, &dest)?;
    }
    let found = scan::identify_path(ctx, &dest).into_iter().find(|i| i.runtime == rt && i.health.usable());
    found.with_context(|| {
        let why = complaint(&dest.join("bin").join(rt.command()));
        let _ = fs::remove_dir_all(&dest);
        format!("{} {} 在本机启动不了，已清除下载的文件{why}", rt.label(), package.version)
    })
}

/// 启动不了的原因。最常见的是精简系统缺库：Node 25 起要 libatomic，musl 版要 libstdc++。
fn complaint(exe: &Path) -> String {
    let out = sys::capture(Command::new(exe).arg("--version"), Duration::from_secs(10));
    let Some(error) = out.and_then(|o| Some(o.stderr.lines().next()?.trim().to_owned())) else { return String::new() };
    let lib = error.split([' ', ':']).find_map(|w| w.split_once(".so."));
    let Some((name, major)) = lib.filter(|(name, _)| ["libatomic", "libstdc++"].contains(name)) else {
        return format!("\n  {error}");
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
        let sudo = if sys::euid() == 0 { "" } else { "sudo " };
        let verb = if verb.is_empty() { String::new() } else { format!("{verb} ") };
        format!("\n  先装上它，再重新运行刚才的命令：{sudo}{tool} {verb}{pkg}")
    });
    format!("\n  缺少系统库 {name}.so.{major}{how}")
}

fn fetch(rt: Runtime, package: &Package, dest: &Path) -> Result<()> {
    let parent = dest.parent().context("目标目录无效")?;
    fs::create_dir_all(parent)?;
    // 半成品放在同一文件系统的隐藏目录里，全部就绪后再改名，中途失败不留残骸。
    let work = parent.join(format!(".partial-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work)?;
    let result = (|| {
        let archive = work.join("archive.tar.gz");
        let label = format!("{} {}", rt.label(), package.version);
        let actual = download(&package.url, &archive, &label)?;
        if !actual.eq_ignore_ascii_case(&package.sha256) {
            bail!("{label} 校验和不符，已丢弃\n  应为 {}\n  实际 {actual}", package.sha256);
        }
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

/// 边下载边计算 SHA-256。
fn download(url: &str, file: &Path, label: &str) -> Result<String> {
    let response = agent().get(url).call().with_context(|| format!("无法下载 {url}"))?;
    let total = response.body().content_length();
    let mut reader = response.into_body().into_reader();
    let mut out = fs::File::create(file)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 256 << 10];
    let (mut done, mut shown) = (0u64, 0u64);
    let live = std::io::stderr().is_terminal();
    loop {
        let n = reader.read(&mut buf).with_context(|| format!("下载 {label} 时连接中断"))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        out.write_all(&buf[..n])?;
        done += n as u64;
        if live && done - shown > 1 << 20 {
            shown = done;
            let percent = total.map_or(String::new(), |t| format!("  {}%", done * 100 / t.max(1)));
            eprint!("\r下载 {label}  {}{percent}   ", ui::human(done));
        }
    }
    if live {
        eprint!("\r\x1b[K");
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// 只删除自己下载的；别人装的给出对应的卸载命令。
pub fn uninstall(ctx: &mut Ctx, rt: Runtime, req: &Req) -> Result<Install> {
    let _lock = ctx.begin()?;
    let mut fit = ctx.installs_of(rt).filter(|i| req.matches(rt, &i.version, true)).cloned().collect::<Vec<_>>();
    fit.sort_by_key(|i| i.owner.kind != OwnerKind::Managed);
    let install = fit.into_iter().next().context("没有登记过这个版本")?;
    if install.owner.kind != OwnerKind::Managed {
        let how =
            install.owner.remove.as_deref().map_or("请用原来的方式卸载".into(), |c| format!("请运行：{c}"));
        bail!("{} 由 {} 管理，{how}", install.spec(), install.owner.name);
    }
    if ctx.default_of(rt).is_some_and(|d| d.exe == install.exe) {
        bail!("{} 正是当前默认版本，先切换再卸载：codamend use {}@<其他版本>", install.spec(), rt.id());
    }
    if crate::clean::in_use(&install.root) {
        bail!("{} 正在运行，先结束使用它的程序", install.spec());
    }
    fs::remove_dir_all(&install.root)?;
    ctx.adopt([]);
    ctx.save()?;
    shim::refresh(ctx)?;
    Ok(install)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_both_checksum_layouts() {
        let list = "aa11  node-v1.tar.gz\nbb22 *node-v1.zip\n";
        assert_eq!(checksum(list, "node-v1.tar.gz").unwrap(), "aa11");
        assert_eq!(checksum(list, "node-v1.zip").unwrap(), "bb22");
        assert!(checksum(list, "node-v1").is_err());
    }
}
