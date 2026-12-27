//! 只隔离能明确找回原项目位置、而原项目已被移走的独立环境。
//! 链接断了、Python 坏了、很久没使用过，都不能证明用户不要这个环境了。

use std::{
    fs, io,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

use crate::{
    clean::Used,
    doctor::Facts,
    journal::{Journal, Status, Step},
    pkgs, scan,
    state::Ctx,
    sys, venv, walk,
};

const TITLE: &str = "隔离原项目已移走的 Python 虚拟环境";

fn plain(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_attributes() & 0x400 == 0)
}

// 只接受标准环境的目录结构。Scripts 里可以有包生成的启动器，不能夹带用户脚本。
fn standard(root: &Path) -> bool {
    let check = || -> Option<()> {
        for entry in fs::read_dir(root).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name().to_str()?.to_ascii_lowercase();
            let dir = entry.file_type().ok()?.is_dir();
            let expected = if dir {
                matches!(name.as_str(), "lib" | "scripts" | "include")
            } else {
                matches!(name.as_str(), ".gitignore" | "pyvenv.cfg" | ".project" | "cachedir.tag" | ".lock")
            };
            if !expected || !plain(&entry.path()) {
                return None;
            }
        }
        for entry in fs::read_dir(root.join("Lib")).ok()? {
            let entry = entry.ok()?;
            if !entry.file_name().eq_ignore_ascii_case("site-packages") || !plain(&entry.path()) {
                return None;
            }
        }
        for entry in fs::read_dir(root.join("Scripts")).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name().to_str()?.to_ascii_lowercase();
            if !entry.file_type().ok()?.is_file()
                || !plain(&entry.path())
                || !(name.ends_with(".exe")
                    || matches!(
                        name.as_str(),
                        "activate"
                            | "activate.bat"
                            | "activate.ps1"
                            | "activate.fish"
                            | "activate.nu"
                            | "activate.csh"
                            | "activate_this.py"
                            | "deactivate.bat"
                            | "pydoc.bat"
                    ))
            {
                return None;
            }
        }
        Some(())
    };
    check().is_some()
}

fn missing_project(root: &Path) -> Option<PathBuf> {
    let note = root.join(".project");
    if !plain(&note) {
        return None;
    }
    let text = sys::read_text(&note)?;
    let path = Path::new(text.trim());
    // 断线盘、卷根、无权查看和断链均不算项目已被删除。
    if !scan::readable(path)
        || !sys::is_local_drive_path(path)
        || !sys::local_fixed_drives().iter().any(|d| path.starts_with(d))
    {
        return None;
    }
    let project = sys::noted_path(text.trim())?;
    let parent = project.parent()?;
    (parent.parent().is_some()
        && parent.is_dir()
        && project == path
        && fs::symlink_metadata(&project).is_err_and(|e| e.kind() == io::ErrorKind::NotFound))
    .then_some(project)
}

fn candidate(ctx: &Ctx, used: &Used, root: &Path) -> Option<PathBuf> {
    let pool = ctx.home.join(".virtualenvs");
    if root.parent() != Some(&pool)
        || !plain(&pool)
        || !plain(root)
        || sys::real_path(root) != root
        || !sys::is_ours(root)
        || used.missing_references()
        || used.blocks_dir(root).is_some()
        || !standard(root)
    {
        return None;
    }
    let project = missing_project(root)?;
    if !plain(&root.join("Scripts"))
        || !plain(&root.join("Lib"))
        || !plain(&root.join("pyvenv.cfg"))
        || !plain(&venv::python(root))
        || !venv::python(root).is_file()
        || venv::sites(root).is_empty()
        || venv::carries(root)
        || venv::is_rigged(root)
        || pkgs::win_born(root).as_deref() != Some(root)
    {
        return None;
    }
    Some(project)
}

pub fn candidates(ctx: &Ctx, facts: &Facts, used: &Used) -> Vec<(PathBuf, PathBuf)> {
    facts.scan.venvs.iter().filter_map(|root| Some((root.clone(), candidate(ctx, used, root)?))).collect()
}

// 隔离后有人往里添了文件或调换了目录，不能跟着清掉。只在用户明确要动手时遍历。
fn fingerprint(root: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    let mut todo = vec![root.to_owned()];
    while let Some(path) = todo.pop() {
        ensure!(!sys::stopped(), "已取消清理");
        let meta = fs::symlink_metadata(&path)?;
        ensure!(meta.file_attributes() & 0x400 == 0 && scan::readable(&path), "虚拟环境内有链接或无法识别的路径");
        let rel = path.strip_prefix(root)?.as_os_str().as_encoded_bytes();
        digest.update(rel.len().to_le_bytes());
        digest.update(rel);
        if meta.is_dir() {
            let mut paths = fs::read_dir(&path)?.map(|e| e.map(|e| e.path())).collect::<io::Result<Vec<_>>>()?;
            paths.sort();
            todo.extend(paths);
        } else {
            digest.update(meta.file_size().to_le_bytes());
            digest.update(meta.last_write_time().to_le_bytes());
        }
    }
    let (volume, id) = sys::file_id(root).context("无法确认虚拟环境的目录标识")?;
    digest.update(volume.to_le_bytes());
    digest.update(id.to_le_bytes());
    let hash: String = digest.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("venv-{hash}"))
}

pub fn isolate(ctx: &Ctx, facts: &Facts, used: &Used, dir: &Path) -> Result<String> {
    let _hold = sys::hold();
    let root = facts.scan.venvs.iter().find(|root| *root == dir).context("这次扫描没有找到该虚拟环境")?;
    let project = candidate(ctx, used, root).context("无法确认原项目已删除或环境无人使用，已保留")?;
    let dest = ctx.layout.quarantine();
    fs::create_dir_all(&dest)?;
    ensure!(plain(&dest) && sys::real_path(&dest) == dest && !dest.starts_with(root), "隔离区位置异常");
    let volume = sys::file_id(root).context("无法确认源磁盘")?.0;
    ensure!(sys::file_id(&dest).is_some_and(|d| d.0 == volume), "隔离区在另一磁盘，已保留原环境");
    let to = dest.join(fingerprint(root)?);
    ensure!(candidate(ctx, used, root).as_ref() == Some(&project), "环境已变化，请重新扫描");
    let step = Step::Move { from: root.clone(), to, why: format!("原项目已不在 {}", project.display()) };
    Ok(Journal::open(ctx.layout.journal()).apply(TITLE, vec![step])?.id)
}

pub fn quarantined(ctx: &Ctx, used: &Used) -> Result<Vec<(PathBuf, u64)>> {
    ensure!(!used.missing_references(), "无法核对所有任务、服务或配置，隔离区已保留");
    let mut list = Vec::new();
    let journal = Journal::open(ctx.layout.journal());
    if let Some(stuck) = journal.stuck()? {
        anyhow::bail!(stuck.unfinished());
    }
    for record in journal.list()? {
        if record.status != Status::Done || record.title != TITLE {
            continue;
        }
        let [Step::Move { from, to, .. }] = record.steps.as_slice() else { continue };
        let dest = ctx.layout.quarantine();
        ensure!(
            to.parent() == Some(&dest)
                && from.parent() == Some(&ctx.home.join(".virtualenvs"))
                && plain(&dest)
                && plain(to)
                && sys::real_path(to) == *to
                && to.is_dir(),
            "隔离区位置异常，请核对记录 {}",
            record.id
        );
        ensure!(
            used.blocks_dir(to).is_none()
                && used.blocks_dir(from).is_none()
                && missing_project(to).is_some()
                && dest.join(fingerprint(to)?) == *to,
            "隔离后的环境有变化或仍可能有人在用，已保留 {}",
            to.display()
        );
        list.push((to.clone(), walk::size(to)));
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_project_alone_does_not_make_an_environment_disposable() -> Result<()> {
        let dir = sys::real_path(&sys::temp_dir("run"));
        let ctx = Ctx::at(&dir);
        let root = dir.join(r".virtualenvs\shop-hash");
        fs::create_dir_all(root.join("Scripts"))?;
        fs::create_dir_all(root.join("Lib/site-packages"))?;
        let project = dir.join("shop");
        fs::write(root.join(".project"), project.to_str().unwrap())?;
        fs::write(root.join("pyvenv.cfg"), "version = 3.12.4\n")?;
        fs::write(venv::python(&root), "test")?;
        let mut used = Used::default();
        assert!(candidate(&ctx, &used, &root).is_none());
        fs::write(venv::activate(&root), format!("VIRTUAL_ENV='{}'\n", root.display()))?;
        assert_eq!(candidate(&ctx, &used, &root), Some(project.clone()));
        fs::write(root.join("Scripts/my-work.ps1"), "保留")?;
        assert!(candidate(&ctx, &used, &root).is_none());
        fs::remove_file(root.join("Scripts/my-work.ps1"))?;
        fs::create_dir(root.join("tmp"))?;
        assert!(candidate(&ctx, &used, &root).is_none());
        fs::remove_dir(root.join("tmp"))?;
        used.blind.push("看不到的入口".into());
        assert!(candidate(&ctx, &used, &root).is_none());
        used.blind.clear();
        fs::create_dir(&project)?;
        assert!(candidate(&ctx, &used, &root).is_none());
        fs::remove_dir(project)?;
        let before = fingerprint(&root)?;
        fs::create_dir(root.join("src"))?;
        assert_ne!(before, fingerprint(&root)?);
        assert!(candidate(&ctx, &used, &root).is_none());
        for path in [r"\\server\share\shop", "relative", r"C:\gone\..\shop"] {
            fs::write(root.join(".project"), path)?;
            assert!(missing_project(&root).is_none());
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
