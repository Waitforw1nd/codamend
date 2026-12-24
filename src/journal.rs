//! 变更记录：先记账再动手，任何一步都能退回去。
//!
//! 记录在执行前就落盘。中途崩溃也没关系：撤销时逐步比对现状，已改的退回、没改的跳过。

use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::{rc, state, sys};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Step {
    /// 写文本文件；`before` 为空表示原来不存在。
    Write { path: PathBuf, before: Option<String>, after: String, why: String },
    /// 建立、改指或删除符号链接；两端为空分别表示原来没有、改后删除。
    Link { path: PathBuf, before: Option<PathBuf>, after: Option<PathBuf>, why: String },
    /// 改名移动，用于隔离目录。
    Move { from: PathBuf, to: PathBuf, why: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// 正在执行；若进程已不在，说明上次中途退出。
    Applying,
    Done,
    Undone,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub title: String,
    pub status: Status,
    pub steps: Vec<Step>,
}

impl Record {
    /// 倒序退回每一步。全部成功就标记为已撤销，否则只留下没退回去的步骤。
    fn roll_back(&mut self) -> Vec<(PathBuf, Outcome)> {
        let (mut out, mut left) = (Vec::new(), Vec::new());
        for step in self.steps.iter().rev() {
            let outcome =
                step.revert().unwrap_or_else(|e| Outcome::Conflict(format!("{}：{e}", step.path().display())));
            if matches!(outcome, Outcome::Conflict(_)) {
                left.insert(0, step.clone());
            }
            out.push((step.path().to_owned(), outcome));
        }
        if left.is_empty() {
            self.status = Status::Undone;
        } else {
            (self.status, self.steps) = (Status::Done, left);
        }
        out
    }
}

pub enum Outcome {
    Restored,
    /// 本来就是修改前的样子。
    Untouched,
    /// 文件后来又被别人改过，只摘除我们加的部分。
    Merged,
    Conflict(String),
}

fn read_text(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn read_link(path: &Path) -> io::Result<Option<PathBuf>> {
    match fs::read_link(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn put_text(path: &Path, text: Option<&str>) -> io::Result<()> {
    match text {
        Some(t) => {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            sys::write_file(path, t)
        }
        None => fs::remove_file(path),
    }
}

fn put_link(path: &Path, target: Option<&Path>) -> io::Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|m| !m.is_symlink()) {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "原位是普通文件或目录，拒绝覆盖"));
    }
    match target {
        Some(t) => sys::replace_link(t, path),
        None => fs::remove_file(path),
    }
}

impl Step {
    pub fn path(&self) -> &Path {
        match self {
            Step::Write { path, .. } | Step::Link { path, .. } => path,
            Step::Move { from, .. } => from,
        }
    }

    /// 现状必须与制定方案时一致，否则说明有人同时在改。
    fn check(&self) -> Result<()> {
        let fresh = match self {
            Step::Write { path, before, .. } => read_text(path)? == *before,
            Step::Link { path, before, .. } => read_link(path).unwrap_or(None) == *before,
            Step::Move { from, to, .. } => from.exists() && fs::symlink_metadata(to).is_err(),
        };
        if !fresh {
            bail!("{} 在方案生成后被改动过，请重新运行", self.path().display());
        }
        Ok(())
    }

    fn run(&self) -> io::Result<()> {
        match self {
            Step::Write { path, after, .. } => put_text(path, Some(after)),
            Step::Link { path, after, .. } => put_link(path, after.as_deref()),
            Step::Move { from, to, .. } => sys::move_dir(from, to),
        }
    }

    fn revert(&self) -> io::Result<Outcome> {
        let path = self.path().display();
        Ok(match self {
            Step::Write { path: p, before, after, .. } => {
                let now = read_text(p)?;
                if now == *before {
                    Outcome::Untouched
                } else if now.as_ref() == Some(after) {
                    put_text(p, before.as_deref())?;
                    Outcome::Restored
                } else if let Some(clean) = now.map(|n| (rc::strip(&n), n)).filter(|(c, n)| c != n) {
                    put_text(p, Some(&clean.0))?;
                    Outcome::Merged
                } else {
                    Outcome::Conflict(format!("{path} 之后又被改过，未自动还原"))
                }
            }
            Step::Link { path: p, before, after, .. } => {
                let now = read_link(p).unwrap_or(None);
                // 链接已经不在、原位变成了普通文件或目录：那是别人的东西，不能覆盖。
                let occupied = now.is_none() && fs::symlink_metadata(p).is_ok();
                if now == *before {
                    Outcome::Untouched
                } else if now == *after && !occupied {
                    put_link(p, before.as_deref())?;
                    Outcome::Restored
                } else {
                    Outcome::Conflict(format!("{path} 现在指向别处，未自动还原"))
                }
            }
            Step::Move { from, to, .. } => match (fs::symlink_metadata(from).is_ok(), to.exists()) {
                (true, false) => Outcome::Untouched,
                (false, true) => match sys::move_dir(to, from) {
                    Ok(()) => Outcome::Restored,
                    Err(e) => Outcome::Conflict(format!("{path} 搬不回来（{e}），内容完好，在 {}", to.display())),
                },
                (_, false) => Outcome::Conflict(format!("{path} 的隔离副本已被清除，无法找回")),
                (true, true) => Outcome::Conflict(format!("{path} 已有新内容，隔离副本仍在 {}", to.display())),
            },
        })
    }
}

pub struct Journal {
    dir: PathBuf,
}

impl Journal {
    pub fn open(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir)?;
        // 启动脚本里可能写着令牌，记录里有它们的副本，不能让别的用户读到。
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        Ok(Self { dir })
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn spare(&self) -> PathBuf {
        self.dir.join("spare")
    }

    fn save(&self, record: &Record) -> Result<()> {
        state::write_json(&self.file(&record.id), record)
    }

    /// 从旧到新。
    pub fn list(&self) -> Result<Vec<Record>> {
        let mut files: Vec<_> = fs::read_dir(&self.dir)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        files.sort();
        files.iter().filter_map(|p| state::read_json(p).transpose()).collect()
    }

    /// 执行一组步骤。任何一步失败都会把已完成的退回去再报错；退不干净就留下记录，之后还能接着撤销。
    pub fn apply(&self, title: &str, steps: Vec<Step>) -> Result<Record> {
        if let Some(stuck) = self.list()?.into_iter().find(|r| r.status == Status::Applying) {
            bail!("上次操作（{}）中途退出，请先运行 codamend undo {} 还原", stuck.title, stuck.id);
        }
        for step in &steps {
            step.check()?;
        }
        let mut id = sys::stamp();
        for n in 2.. {
            if !self.file(&id).exists() {
                break;
            }
            id = format!("{}-{n}", sys::stamp());
        }
        let mut record = Record { id, title: title.to_owned(), status: Status::Applying, steps };
        self.save(&record)?;
        // 磁盘可能恰好在中途写满，而还原和收尾也要写文件。先占住一块，到时候让出来。
        let need = fs::metadata(self.file(&record.id))?.len() + 64 * 1024;
        if let Err(e) = sys::reserve(&self.spare(), need) {
            let _ = fs::remove_file(self.spare());
            fs::remove_file(self.file(&record.id))?;
            return Err(e).context("磁盘空间不足，没有改动任何文件");
        }
        let failed = record.steps.iter().enumerate().find_map(|(i, step)| Some((i, step.run().err()?)));
        let _ = fs::remove_file(self.spare());
        let (what, e) = match failed {
            Some((i, e)) => {
                let what = format!("修改 {} 失败", record.steps[i].path().display());
                // 失败的那一步也可能做了一半，一起退。
                record.steps.truncate(i + 1);
                (what, e.into())
            }
            None => {
                record.status = Status::Done;
                match self.save(&record) {
                    Ok(()) => return Ok(record),
                    Err(e) => ("更新记录失败".to_owned(), e),
                }
            }
        };
        Err(e.context(match self.discard(record) {
            Ok(()) => format!("{what}，已全部还原"),
            Err(more) => format!("{what}，{more:#}"),
        }))
    }

    /// 倒序撤销；返回每一步的结果。只有全部成功才标记为已撤销，否则记录里只留下没退回去的步骤，处理后可以再试。
    pub fn undo(&self, record: &mut Record) -> Result<Vec<(PathBuf, Outcome)>> {
        // 上次中途断电时可能留下。
        let _ = fs::remove_file(self.spare());
        let out = record.roll_back();
        self.save(record).context("文件已经处理完，但记录没能更新")?;
        Ok(out)
    }

    /// 隔离的副本已经彻底删除：对应的步骤不再可撤销，从记录里去掉。
    ///
    /// 留着的话，以后撤销会先摘掉原位的链接，再发现副本没了，反而弄坏还能用的路径。
    pub fn forget(&self, purged: &Path) -> Result<()> {
        for mut record in self.list()? {
            let hit = record.steps.iter().find_map(|s| match s {
                Step::Move { from, to, .. } if to == purged => Some(from.clone()),
                _ => None,
            });
            let Some(from) = hit else { continue };
            record.steps.retain(|s| s.path() != from);
            if record.steps.is_empty() {
                fs::remove_file(self.file(&record.id))?;
            } else {
                self.save(&record)?;
            }
        }
        Ok(())
    }

    /// 只退回其中一部分步骤，并从记录里删去。
    pub fn withdraw(&self, record: &mut Record, pick: impl Fn(&Step) -> bool) -> Result<()> {
        for step in record.steps.iter().rev().filter(|s| pick(s)) {
            if let Outcome::Conflict(why) = step.revert()? {
                bail!(why);
            }
        }
        record.steps.retain(|s| !pick(s));
        self.save(record)
    }

    /// 整笔作废：全部退回，不留记录。退不干净时记录还在，可以处理后再撤销。
    pub fn discard(&self, mut record: Record) -> Result<()> {
        let out = record.roll_back();
        if record.status == Status::Undone {
            return fs::remove_file(self.file(&record.id)).map_err(Into::into);
        }
        // 磁盘写满时记录更新不了也没关系：原先那份更全，再撤销时会跳过已经退回的。
        let _ = self.save(&record);
        let left = out.into_iter().filter_map(|(_, o)| if let Outcome::Conflict(why) = o { Some(why) } else { None });
        bail!("自动还原不完整，处理后运行 codamend undo 接着还原（{}）", left.collect::<Vec<_>>().join("；"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn setup(tag: &str) -> (PathBuf, Journal) {
        let dir = sys::temp_dir(tag);
        let journal = Journal::open(dir.join("journal")).unwrap();
        (dir, journal)
    }
    fn write(path: PathBuf, before: Option<&str>, after: &str) -> Step {
        Step::Write { path, before: before.map(Into::into), after: after.into(), why: String::new() }
    }

    #[test]
    fn undo_restores_files_links_and_moves() {
        let (dir, j) = setup("undo");
        fs::write(dir.join("a"), "1").unwrap();
        symlink("/old", dir.join("l")).unwrap();
        symlink("/gone", dir.join("dead")).unwrap();
        fs::create_dir(dir.join("d")).unwrap();
        let link = |name: &str, before: Option<&str>, after: Option<&str>| Step::Link {
            path: dir.join(name),
            before: before.map(Into::into),
            after: after.map(Into::into),
            why: String::new(),
        };
        let steps = vec![
            write(dir.join("a"), Some("1"), "2"),
            write(dir.join("new/file"), None, "x"),
            link("l", Some("/old"), Some("/new")),
            link("dead", Some("/gone"), None),
            Step::Move { from: dir.join("d"), to: dir.join("q/d"), why: String::new() },
            link("d", None, Some("/kept")),
        ];
        let mut rec = j.apply("t", steps).unwrap();
        assert_eq!(fs::read_link(dir.join("d")).unwrap(), Path::new("/kept"));
        assert!(fs::symlink_metadata(dir.join("dead")).is_err());
        let out = j.undo(&mut rec).unwrap();
        assert!(out.iter().all(|(_, o)| matches!(o, Outcome::Restored)));
        assert_eq!(fs::read_to_string(dir.join("a")).unwrap(), "1");
        assert!(!dir.join("new/file").exists());
        assert_eq!(fs::read_link(dir.join("l")).unwrap(), Path::new("/old"));
        assert_eq!(fs::read_link(dir.join("dead")).unwrap(), Path::new("/gone"));
        assert!(fs::symlink_metadata(dir.join("d")).unwrap().is_dir());
        // 再撤销一次不应有任何动作。
        assert!(j.undo(&mut rec).unwrap().iter().all(|(_, o)| matches!(o, Outcome::Untouched)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn links_never_overwrite_real_files() {
        let (dir, j) = setup("occupied");
        let path = dir.join("f");
        let step = |before: Option<&str>, after: Option<&str>| Step::Link {
            path: path.clone(),
            before: before.map(Into::into),
            after: after.map(Into::into),
            why: String::new(),
        };
        fs::write(&path, "用户的数据").unwrap();
        assert!(j.apply("t", vec![step(None, Some("/x"))]).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "用户的数据");
        // 我们删掉的断链后来被真文件占了位置，撤销时要报告而不是覆盖。
        fs::remove_file(&path).unwrap();
        symlink("/gone", &path).unwrap();
        let mut rec = j.apply("t", vec![step(Some("/gone"), None)]).unwrap();
        fs::write(&path, "新文件").unwrap();
        assert!(matches!(j.undo(&mut rec).unwrap()[0].1, Outcome::Conflict(_)));
        assert_eq!(fs::read_to_string(&path).unwrap(), "新文件");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failure_midway_rolls_everything_back() {
        let (dir, j) = setup("fail");
        fs::write(dir.join("a"), "1").unwrap();
        fs::write(dir.join("notdir"), "").unwrap();
        fs::create_dir(dir.join("d")).unwrap();
        // 目标位置在一个普通文件下面，检查时看不出来，执行到第二步才失败。
        let stuck = Step::Move { from: dir.join("d"), to: dir.join("notdir/x"), why: String::new() };
        let why = j.apply("t", vec![write(dir.join("a"), Some("1"), "2"), stuck]).unwrap_err().to_string();
        assert!(why.contains("已全部还原"), "{why}");
        assert_eq!(fs::read_to_string(dir.join("a")).unwrap(), "1");
        assert!(j.list().unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn incomplete_rollback_says_so_and_can_be_resumed() {
        let (dir, j) = setup("half");
        fs::create_dir(dir.join("d")).unwrap();
        fs::create_dir(dir.join("e")).unwrap();
        fs::write(dir.join("notdir"), "").unwrap();
        let away = |from: &str, to: &str| Step::Move { from: dir.join(from), to: dir.join(to), why: String::new() };
        // 第二步又建出了 d，等第三步失败时，第一步就搬不回来了。
        let steps = vec![away("d", "q"), write(dir.join("d/new"), None, "x"), away("e", "notdir/x")];
        let why = j.apply("t", steps).unwrap_err().to_string();
        assert!(why.contains("还原不完整") && !why.contains("已全部还原"), "{why}");
        let mut rec = j.list().unwrap().remove(0);
        assert_eq!((rec.status, rec.steps.len()), (Status::Done, 1));
        fs::remove_dir(dir.join("d")).unwrap();
        j.undo(&mut rec).unwrap();
        assert!(rec.status == Status::Undone && dir.join("d").is_dir() && !dir.join("q").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stale_plan_is_refused_before_touching_anything() {
        let (dir, j) = setup("stale");
        fs::write(dir.join("a"), "1").unwrap();
        fs::write(dir.join("b"), "changed").unwrap();
        let steps = vec![write(dir.join("a"), Some("1"), "2"), write(dir.join("b"), Some("1"), "2")];
        assert!(j.apply("t", steps).is_err());
        assert_eq!(fs::read_to_string(dir.join("a")).unwrap(), "1");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn later_edits_survive_undo_or_are_reported() {
        let (dir, j) = setup("merge");
        let rc_file = dir.join(".bashrc");
        let after = format!("alias a=b\n{}", rc::block("$HOME/.codamend/env.sh", false));
        fs::write(&rc_file, "alias a=b\n").unwrap();
        fs::write(dir.join("plain"), "1").unwrap();
        let steps = vec![write(rc_file.clone(), Some("alias a=b\n"), &after), write(dir.join("plain"), Some("1"), "2")];
        let mut rec = j.apply("t", steps).unwrap();
        fs::write(&rc_file, after + "alias user=added\n").unwrap();
        fs::write(dir.join("plain"), "3").unwrap();
        let out = j.undo(&mut rec).unwrap();
        assert!(matches!(out[0].1, Outcome::Conflict(_)) && matches!(out[1].1, Outcome::Merged));
        assert_eq!(fs::read_to_string(&rc_file).unwrap(), "alias a=b\nalias user=added\n");
        assert_eq!(fs::read_to_string(dir.join("plain")).unwrap(), "3");
        assert_eq!(rec.status, Status::Done, "有冲突时不能谎称已撤销");
        assert_eq!(rec.steps.len(), 1, "只留下没退回去的那一步");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn purged_copies_leave_the_link_working() {
        let (dir, j) = setup("purge");
        let (old, kept, away) = (dir.join("old"), dir.join("kept"), dir.join("q/old"));
        fs::create_dir(&old).unwrap();
        fs::create_dir(&kept).unwrap();
        let steps = vec![
            Step::Move { from: old.clone(), to: away.clone(), why: String::new() },
            Step::Link { path: old.clone(), before: None, after: Some(kept.clone()), why: String::new() },
        ];
        j.apply("t", steps).unwrap();
        fs::remove_dir(&away).unwrap();
        j.forget(&away).unwrap();
        assert!(j.list().unwrap().is_empty());
        assert_eq!(fs::read_link(&old).unwrap(), kept);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_run_blocks_new_changes_until_undone() {
        let (dir, j) = setup("crash");
        fs::write(dir.join("a"), "2").unwrap();
        fs::write(dir.join("b"), "1").unwrap();
        // 模拟执行完第一步后崩溃。
        let steps = vec![write(dir.join("a"), Some("1"), "2"), write(dir.join("b"), Some("1"), "2")];
        j.save(&Record { id: "x".into(), title: "t".into(), status: Status::Applying, steps }).unwrap();
        assert!(j.apply("next", vec![]).is_err());
        let mut rec = j.list().unwrap().remove(0);
        fs::write(dir.join("b"), "别人改的").unwrap();
        assert!(matches!(j.undo(&mut rec).unwrap()[0].1, Outcome::Conflict(_)));
        assert!(j.apply("next", vec![]).is_ok(), "剩下的冲突由用户处理，不能一直挡着后面的操作");
        fs::write(dir.join("b"), "1").unwrap();
        j.undo(&mut rec).unwrap();
        assert_eq!(rec.status, Status::Undone);
        assert_eq!(fs::read_to_string(dir.join("a")).unwrap(), "1");
        assert_eq!(fs::read_to_string(dir.join("b")).unwrap(), "1");
        fs::remove_dir_all(dir).unwrap();
    }
}
