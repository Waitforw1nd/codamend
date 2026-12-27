//! 下载和首次试跑都留在 .partial，验证通过才让扫描看到新目录。

use std::{
    fs,
    io::{self, BufReader, Read},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};

use super::{Package, Target, fetch_verified};
use crate::{
    clean,
    model::{Health, Install, Owner, OwnerKind, Runtime},
    scan,
    state::Ctx,
    sys,
    version::Version,
};

pub(super) fn check_jdk(major: u64, arch: &str, version: &Version, name: &str, url: &str) -> Result<()> {
    let prefix = format!("https://github.com/adoptium/temurin{major}-binaries/releases/download/");
    let release = url.strip_prefix(&prefix).and_then(|rest| rest.split_once('/'));
    ensure!(
        version.major() == major
            && version.pre.is_none()
            && name.starts_with(&format!("OpenJDK{major}U-jdk_{arch}_windows_hotspot_"))
            && name.ends_with(".zip")
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            && release.is_some_and(|(tag, file)| file == name
                && tag.starts_with("jdk")
                && tag.replace("%2B", "+").bytes().all(|b| b.is_ascii_alphanumeric() || b".+-_".contains(&b))),
        "Adoptium 没有给出对应 Windows JDK 的官方发布地址，没有下载"
    );
    Ok(())
}

fn plain_dir(path: &Path) -> bool {
    const REPARSE: u32 = 0x400;
    fs::symlink_metadata(sys::long_path(path)).is_ok_and(|m| m.is_dir() && m.file_attributes() & REPARSE == 0)
}

fn prepare_dir(path: &Path) -> Result<()> {
    match fs::create_dir(sys::long_path(path)) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        result => result?,
    }
    ensure!(plain_dir(path), "安装目录不是普通目录，未改动：{}", path.display());
    Ok(())
}

fn partial(ctx: &Ctx) -> Result<PathBuf> {
    let base = ctx.layout.installs();
    ensure!(sys::is_local_drive_path(&base), "安装目录需要在本地磁盘");
    prepare_dir(&base)?;
    let partial = ctx.layout.partial();
    prepare_dir(&partial)?;
    Ok(partial)
}

/// 调用方持有 install.lock，只有本次新建的工作目录可以写入。
pub fn stage<T>(ctx: &Ctx, prepare: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let work = partial(ctx)?.join(format!("stage-{}", sys::random()?));
    fs::create_dir(&work)?;
    let result = prepare(&work);
    if plain_dir(&work) {
        let _ = fs::remove_dir_all(&work);
    }
    result
}

pub fn sweep(ctx: &Ctx) {
    let dir = ctx.layout.partial();
    if !sys::is_local_drive_path(&dir) || !plain_dir(&ctx.layout.installs()) || !plain_dir(&dir) {
        return;
    }
    let Some(_alone) = sys::lock_now(&ctx.layout.root.join("install.lock")) else { return };
    for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(("stage" | "gone", id)) = name.to_str().and_then(|s| s.split_once('-')) else { continue };
        if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) && plain_dir(&entry.path()) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Windows 上改名失败往往是文件被占用，绝不回退到原位逐个删除。
pub fn remove(ctx: &Ctx, root: &Path) -> Result<()> {
    let parent = root.parent().context("不能移除卷根目录")?;
    let managed = Runtime::ALL.into_iter().any(|rt| parent == ctx.layout.installs().join(rt.id()));
    ensure!(
        (managed || parent == ctx.layout.quarantine())
            && plain_dir(parent)
            && plain_dir(root)
            && sys::real_path(root) == root,
        "没有移除不属于 codamend 的目录"
    );
    let _alone = sys::lock_now(&ctx.layout.root.join("install.lock")).context("另一个 codamend 正在安装或清理")?;
    let gone = partial(ctx)?.join(format!("gone-{}", sys::random()?));
    if let Some(why) = clean::running(root) {
        anyhow::bail!("{}，没有删除 {}", why, ctx.show(root));
    }
    ensure!(!sys::stopped(), "已停止清理");
    sys::move_dir(root, &gone).with_context(|| format!("无法移走 {}，请先关闭占用它的程序", ctx.show(root)))?;
    fs::remove_dir_all(&gone).with_context(|| format!("有些文件被占用，剩下的在 {}", ctx.show(&gone)))
}

fn unoccupied(dest: &Path) -> Result<()> {
    if dest.is_dir()
        && plain_dir(dest)
        && let Some(why) = clean::running(dest)
    {
        anyhow::bail!("{why}，没有覆盖 {}", dest.display());
    }
    ensure!(
        matches!(fs::symlink_metadata(dest), Err(e) if e.kind() == io::ErrorKind::NotFound),
        "目标已存在或正在使用，没有覆盖：{}。请先检查原有安装和占用它的程序",
        dest.display()
    );
    Ok(())
}

pub(super) fn obtain(ctx: &Ctx, rt: Runtime, package: &Package) -> Result<Install> {
    super::stage(ctx, |work| {
        let shelf = ctx.layout.installs().join(rt.id());
        prepare_dir(&shelf)?;
        let dest = shelf.join(package.version.to_string());
        unoccupied(&dest)?;
        let archive = work.join("archive");
        fetch_verified(ctx, rt, package, &archive)?;
        let top = unpack(rt, &archive, &work.join("out")).context("解压失败")?;
        let mut install = verify(rt, &top, &package.version)?;
        ensure!(!sys::stopped(), "安装已中断");
        // 暂存和落盘目录都在同一卷，移动操作不带覆盖标志。
        ensure!(plain_dir(&ctx.layout.installs()) && plain_dir(&shelf), "安装目录已变动，未放入");
        unoccupied(&dest)?;
        sys::move_dir(&top, &dest)
            .with_context(|| format!("无法放入 {}，请检查是否已有安装或被其他程序占用", ctx.show(&dest)))?;
        install.exe = dest.join(install.exe.strip_prefix(&top)?);
        install.root = dest;
        Ok(install)
    })
}

fn verify(rt: Runtime, root: &Path, version: &Version) -> Result<Install> {
    let exe = rt.exe_candidates(root).into_iter().next().context("安装布局未知")?;
    let arch = Target::detect()?.pick("x64", "arm64");
    ensure!(sys::binary_arch(&exe).as_deref() == Some(arch), "没有找到 {arch} 版 {}", rt.exe_name());
    match rt {
        Runtime::Node => ensure!(root.join("npm.cmd").is_file(), "下载的 Node.js 缺少 npm"),
        Runtime::Java => ensure!(root.join("bin/javac.exe").is_file(), "下载的 JDK 缺少 javac"),
        _ => (),
    }
    let out = scan::first_run(rt, &exe).map_err(anyhow::Error::msg)?;
    ensure!(out.ok, "{} 启动失败：{}", rt.label(), out.stderr.lines().next().unwrap_or_default());
    let reported = if rt == Runtime::Python {
        let mut words = out.stdout.split_whitespace();
        let version = words.next().and_then(|s| Version::parse(rt, s));
        ensure!(words.next() == Some("cpython"), "下载的 Python 不是 CPython");
        if let Some(code) = words.next() {
            anyhow::bail!("下载的 Python 不完整：{}", scan::note_text(code));
        }
        version
    } else {
        scan::self_report(rt, &out)
    };
    ensure!(reported.as_ref() == Some(version), "{} 自报版本与下载的 {version} 不符", rt.label());
    Ok(Install {
        runtime: rt,
        version: version.clone(),
        root: root.to_path_buf(),
        arch: Some(arch.into()),
        flavor: (rt == Runtime::Java).then(|| "Temurin".into()),
        owner: Owner { kind: OwnerKind::Managed, name: "codamend".into(), remove: None },
        health: Health::Ok { notes: Vec::new() },
        size: None,
        mtime: Install::stamp(&exe).context("读取新安装的文件时间失败")?,
        exe,
    })
}

// Windows 会把冒号解释为数据流，普通路径 API 会吞掉尾部的点或空格。
fn member(out: &Path, bytes: &[u8]) -> Result<PathBuf> {
    let name = std::str::from_utf8(bytes)?;
    let mut path = out.to_owned();
    for part in name.strip_suffix('/').unwrap_or(name).split('/') {
        let stem = part.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
        let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
            || ["COM", "LPT"]
                .iter()
                .any(|p| stem.strip_prefix(p).is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n)));
        ensure!(
            !part.is_empty()
                && !part.ends_with(['.', ' '])
                && !device
                && !part.contains(['\\', ':', '"', '<', '>', '|', '?', '*'])
                && !part.chars().any(char::is_control),
            "压缩包中有非法的 Windows 路径"
        );
        path.push(part);
    }
    Ok(path)
}

fn unpack(rt: Runtime, archive: &Path, out: &Path) -> Result<PathBuf> {
    fs::create_dir(out)?;
    let mut bytes = 4u64 << 30;
    let mut entries = 200_000usize;
    let mut extract = |path: PathBuf, dir: bool, size: u64, src: &mut dyn Read| -> Result<()> {
        ensure!(!sys::stopped(), "安装已中断");
        entries = entries.checked_sub(1).context("压缩包里文件过多")?;
        bytes = bytes.checked_sub(size).context("解压后文件过大")?;
        let parent = if dir { &path } else { path.parent().context("文件路径无效")? };
        fs::create_dir_all(sys::long_path(parent))?;
        if !dir {
            let mut file = fs::File::create_new(sys::long_path(&path))?;
            ensure!(io::copy(&mut src.take(size + 1), &mut file)? == size, "文件长度不符");
        }
        Ok(())
    };
    let reader = BufReader::new(fs::File::open(archive)?);
    if rt == Runtime::Python {
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(reader));
        for entry in tar.entries()? {
            let mut entry = entry?;
            let kind = entry.header().entry_type();
            ensure!(kind.is_dir() || kind.is_file(), "不接受压缩包里的链接或特殊文件");
            extract(member(out, &entry.path_bytes())?, kind.is_dir(), entry.size(), &mut entry)?;
        }
    } else {
        let mut zip = zip::ZipArchive::new(reader)?;
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i)?;
            ensure!(!entry.is_symlink(), "不接受压缩包里的链接");
            extract(member(out, entry.name_raw())?, entry.is_dir(), entry.size(), &mut entry)?;
        }
    }
    let mut dirs = fs::read_dir(out)?;
    let top = dirs.next().context("压缩包是空的")??.path();
    ensure!(dirs.next().is_none() && plain_dir(&top), "压缩包必须只有一个顶层目录");
    Ok(top)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::{default_req, locate_for};
    use serde_json::json;
    use std::io::Write;
    use zip::{ZipWriter, write::SimpleFileOptions};

    #[test]
    fn selects_native_windows_packages_from_mixed_indexes() -> Result<()> {
        let mut ctx = Ctx::at(Path::new(r"C:\Users\user"));
        let sha = "c".repeat(64);
        for arm in [false, true] {
            let target = Target { arm, musl: false };
            let node_arch = target.pick("x64", "arm64");
            let python_arch = target.pick("x86_64", "aarch64");
            let go_arch = target.pick("amd64", "arm64");
            let java_arch = target.pick("x64", "aarch64");
            let pick = |ctx: &Ctx, rt, get: &dyn Fn(&str) -> Result<String>| {
                locate_for(ctx, rt, &default_req(rt), true, &target, get)
            };
            let node = format!("node-v22.1.0-win-{node_arch}.zip");
            ctx.config.mirror.insert(Runtime::Node, "https://mirror.example/node/".into());
            let p = pick(&ctx, Runtime::Node, &|url| {
                assert!(url.starts_with("https://mirror.example/node/"));
                if url.ends_with("/index.json") {
                    Ok(json!([
                        {"version":"v26.0.0","lts":"x","files":["linux-x64","win-x64-msi"]},
                        {"version":"v24.1.0","lts":false,"files":["win-x64-zip","win-arm64-zip"]},
                        {"version":"v22.1.0","lts":"y","files":["win-x64-zip","win-arm64-zip"]}
                    ])
                    .to_string())
                } else {
                    assert!(url.ends_with("/v22.1.0/SHASUMS256.txt"));
                    Ok(format!("{sha} *{node}"))
                }
            })?;
            assert_eq!(p.url, format!("https://mirror.example/node/v22.1.0/{node}"));
            assert_eq!(p.sha256, sha);
            let go = format!("go1.24.1.windows-{go_arch}.zip");
            let p = pick(&ctx, Runtime::Go, &|url| {
                assert!(url.contains("include=all"));
                Ok(json!([{"stable":true,"version":"go1.24.1","files":[
                    {"os":"windows","arch":go_arch,"kind":"installer","filename":"go.msi"},
                    {"os":"windows","arch":go_arch,"kind":"archive","filename":go,"sha256":sha}
                ]}])
                .to_string())
            })?;
            assert_eq!(p.url, format!("https://go.dev/dl/{go}"));
            let py = format!("cpython-3.13.9+20251031-{python_arch}-pc-windows-msvc-install_only_stripped.tar.gz");
            let p = pick(&ctx, Runtime::Python, &|url| {
                assert!(url.ends_with("/latest/download/SHA256SUMS"));
                Ok(format!(
                    "{sha}  {py}\n{sha}  cpython-3.15.0+20251031-{python_arch}-unknown-linux-gnu-install_only_stripped.tar.gz"
                ))
            })?;
            assert!(p.url.ends_with(&format!("/20251031/{}", py.replace('+', "%2B"))));
            let name = format!("OpenJDK21U-jdk_{java_arch}_windows_hotspot_21.0.9_10.zip");
            let jdk =
                format!("https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.9%2B10/{name}");
            let p = pick(&ctx, Runtime::Java, &|url| {
                if url.ends_with("available_releases") {
                    return Ok(json!({"available_lts_releases":[17,21]}).to_string());
                }
                assert!(url.contains(&format!("architecture={java_arch}&image_type=jdk&os=windows")));
                Ok(json!([{"version":{"openjdk_version":"21.0.9+10-LTS"},"binary":{"package":{
                    "name":name, "link":jdk, "checksum":sha
                }}}])
                .to_string())
            })?;
            assert_eq!(p.url, jdk);
            assert!(check_jdk(21, java_arch, &p.version, &name, &jdk.replace("temurin21-", "other-")).is_err());
            assert!(check_jdk(21, java_arch, &p.version, &name, &jdk.replace("jdk-21", "jdk-21/../..")).is_err());
        }
        Ok(())
    }

    #[test]
    fn zip_and_tar_only_extract_regular_files_under_one_root() -> Result<()> {
        let dir = sys::temp_dir("archive");
        let file = dir.join("data");
        let mut zip = ZipWriter::new(fs::File::create(&file)?);
        zip.start_file(
            "go/bin/go.exe",
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated),
        )?;
        zip.write_all(b"xyz")?;
        zip.finish()?;
        let root = unpack(Runtime::Go, &file, &dir.join("go"))?;
        assert_eq!(fs::read(root.join("bin/go.exe"))?, b"xyz");

        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(fs::File::create(&file)?, Default::default()));
        let mut header = tar::Header::new_gnu();
        header.set_size(3);
        header.set_cksum();
        tar.append_data(&mut header, "python/python.exe", &b"abc"[..])?;
        tar.into_inner()?.finish()?;
        let root = unpack(Runtime::Python, &file, &dir.join("tar"))?;
        assert_eq!(fs::read(root.join("python.exe"))?, b"abc");

        let mut zip = ZipWriter::new(fs::File::create(&file)?);
        zip.add_symlink("node/link", "elsewhere", SimpleFileOptions::default())?;
        zip.finish()?;
        assert!(unpack(Runtime::Node, &file, &dir.join("link")).is_err());
        for bad in ["a/../b", "/node", "d:/bin", "a/nul.txt", "node.exe:stream", "a//b", "a/b. ", r"a\..\b", "COM¹.txt"]
        {
            assert!(member(&dir, bad.as_bytes()).is_err(), "{bad}");
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn occupied_target_and_aborted_work_are_never_reused() -> Result<()> {
        let dir = sys::temp_dir("partial");
        let ctx = Ctx::at(&dir);
        let dest = ctx.layout.installs().join("node/22.1.0");
        fs::create_dir_all(&dest)?;
        let file = dest.join("node.exe");
        fs::write(&file, b"original")?;
        let _open = fs::File::open(&file)?;
        let package = Package {
            version: Version::parse(Runtime::Node, "22.1.0").unwrap(),
            url: "invalid".into(),
            sha256: String::new(),
        };
        assert!(obtain(&ctx, Runtime::Node, &package).unwrap_err().to_string().contains("没有覆盖"));
        assert_eq!(fs::read(&file)?, b"original");
        let leftover = ctx.layout.partial().join(format!("stage-{}", sys::random()?));
        let other = ctx.layout.partial().join("stage-private");
        fs::create_dir(&other)?;
        fs::create_dir(&leftover)?;
        let lock = sys::lock_now(&ctx.layout.root.join("install.lock")).context("获取安装锁")?;
        sweep(&ctx);
        assert!(leftover.is_dir());
        drop(lock);
        sweep(&ctx);
        assert!(!leftover.exists() && other.exists());
        let outside = dir.join("other");
        fs::create_dir(&outside)?;
        let alias = format!("stage-{}", sys::random()?);
        sys::create_junction(&outside, &ctx.layout.partial().join(alias))?;
        fs::write(outside.join("mine"), b"user")?;
        sweep(&ctx);
        assert!(outside.join("mine").exists());
        drop(_open);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn locked_quarantine_is_not_deleted_in_place() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = sys::temp_dir("quarantine");
        let ctx = Ctx::at(&dir);
        let root = ctx.layout.quarantine().join("one");
        fs::create_dir_all(&root)?;
        fs::write(root.join("locked"), b"busy")?;
        fs::write(root.join("free"), b"keep")?;
        let lock = fs::OpenOptions::new().read(true).share_mode(0).open(root.join("locked"))?;
        assert!(remove(&ctx, &root).is_err());
        assert_eq!(fs::read(root.join("free"))?, b"keep");
        drop(lock);
        assert_eq!(fs::read(root.join("locked"))?, b"busy");
        remove(&ctx, &root)?;
        assert!(!root.exists());
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn wrong_digest_stops_before_extraction() -> Result<()> {
        let dir = sys::temp_dir("integrity");
        let ctx = Ctx::at(&dir);
        fs::create_dir(&ctx.layout.root)?;
        let (url, server) = crate::install::tests::serve(&["HTTP/1.1 200 OK\nContent-Length: 3\n\nabc"]);
        let package = Package { version: Version::parse(Runtime::Go, "1.25.1").unwrap(), url, sha256: "0".repeat(64) };
        let err = obtain(&ctx, Runtime::Go, &package).unwrap_err();
        assert!(err.to_string().contains("校验和不符"), "{err}");
        assert_eq!(server.join().unwrap().len(), 1);
        assert!(!ctx.layout.installs().join("go/1.25.1").exists());
        assert_eq!(fs::read_dir(ctx.layout.partial())?.count(), 0);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
