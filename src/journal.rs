//! 变更记录：先记账再动手，任何一步都能退回去。
//!
//! 记录在执行前就落盘。中途崩溃也没关系：撤销时逐步比对现状，已改的退回、没改的跳过。

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::{
    agents,
    model::Runtime,
    rc, state, sys,
    win::registry::{RegHive, RegRoot, RegValue},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Step {
    /// 写文本文件；两端为空分别表示原来没有、改后删除。
    Write { path: PathBuf, before: Option<String>, after: Option<String>, why: String },
    /// 建立、改指或删除符号链接（Windows 上也含目录联接）；两端为空分别表示原来没有、改后删除。
    Link { path: PathBuf, before: Option<PathBuf>, after: Option<PathBuf>, why: String },
    /// 改名移动，用于隔离目录。
    Move { from: PathBuf, to: PathBuf, why: String },
    /// 修改 Windows 注册表键值（同时保存改动前后的未展开原文与注册表类型，撤销后内容和类型一字不差）。
    Registry {
        #[serde(default)]
        root: RegRoot,
        hive: RegHive,
        subkey: String,
        name: String,
        /// 显示与冲突提示用的注册表逻辑路径，如 `HKCU\Environment\Path`。
        key_path: PathBuf,
        before: Option<RegValue>,
        after: Option<RegValue>,
        /// 改动前导出的 `.reg` 备份文件（可选）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backup_reg: Option<PathBuf>,
        why: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// 正在执行、还没有验收，或者正在撤销；若进程已不在，说明上次中途退出。
    Applying,
    Done,
    Undone,
}

/// 换过的默认版本：(原来的, 换成的)，都是可执行文件的路径。
pub type Swaps = BTreeMap<Runtime, (Option<PathBuf>, Option<PathBuf>)>;

#[derive(Debug, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub title: String,
    pub status: Status,
    pub steps: Vec<Step>,
    /// 默认版本写在登记表里，这里只记下换了什么，由 `rescue::undo` 换回去。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub defaults: Swaps,
    /// Windows 隔离目录仅能整份移走。已确认清空且目录已移走时，不能再撤销。
    #[cfg(windows)]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub purging: bool,
}

impl Record {
    pub fn unfinished(&self) -> String {
        format!("上次的“{}”没有做完就停了，先还原它：codamend undo {}", self.title, self.id)
    }

    /// 倒序退回每一步。全部成功就标记为已撤销，否则只留下没退回去的步骤。`half` 见 `Step::revert`。
    fn roll_back(&mut self, half: bool) -> Vec<(PathBuf, Outcome)> {
        let (mut out, mut left) = (Vec::new(), Vec::new());
        for step in self.steps.iter().rev() {
            if !matches!(step, Step::Registry { .. }) {
                sys::tidy(step.path());
            }
            if let Step::Move { to, .. } = step {
                sys::tidy(to);
            }
            let outcome =
                step.revert(half).unwrap_or_else(|e| Outcome::Conflict(format!("{}：{e}", step.path().display())));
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
    /// 构造一条注册表键值变更步骤（连同未展开原文与类型一并记账）。
    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn registry(
        root: RegRoot,
        hive: RegHive,
        subkey: impl Into<String>,
        name: impl Into<String>,
        before: Option<RegValue>,
        after: Option<RegValue>,
        backup_reg: Option<PathBuf>,
        why: impl Into<String>,
    ) -> Self {
        let (subkey, name) = (subkey.into(), name.into());
        let key_path = PathBuf::from(format!(r"{}\{}\{}", hive.short_name(), subkey.trim_matches('\\'), name));
        Step::Registry { root, hive, subkey, name, key_path, before, after, backup_reg, why: why.into() }
    }

    pub fn path(&self) -> &Path {
        match self {
            Step::Write { path, .. } | Step::Link { path, .. } => path,
            Step::Move { from, .. } => from,
            Step::Registry { key_path, .. } => key_path,
        }
    }

    pub fn why(&self) -> &str {
        match self {
            Step::Write { why, .. } | Step::Link { why, .. } | Step::Move { why, .. } | Step::Registry { why, .. } => {
                why
            }
        }
    }

    /// 现状必须与制定方案时一致，否则说明有人同时在改。
    fn check(&self) -> Result<()> {
        let fresh = match self {
            Step::Write { path, before, .. } => read_text(path)? == *before,
            Step::Link { path, before, .. } => read_link(path).unwrap_or(None) == *before,
            Step::Move { from, to, .. } => from.exists() && fs::symlink_metadata(to).is_err(),
            Step::Registry { .. } => todo!("step3: 校验注册表当前原文与类型是否与 before 一致"),
        };
        if !fresh {
            bail!("{} 在方案生成后被改动过，请重新运行", self.path().display());
        }
        Ok(())
    }

    fn run(&self) -> io::Result<()> {
        match self {
            Step::Write { path, after, .. } => put_text(path, after.as_deref()),
            Step::Link { path, after, .. } => put_link(path, after.as_deref()),
            Step::Move { from, to, .. } => sys::move_dir(from, to),
            Step::Registry { .. } => todo!("step3: 按 after 的值与类型写入或删除注册表键值并广播"),
        }
    }

    /// `half`：上次可能停在写某个文件的中途，见到半截的内容不要当成是用户改的。
    fn revert(&self, half: bool) -> io::Result<Outcome> {
        let path = self.path().display();
        Ok(match self {
            Step::Write { path: p, before, after, .. } => {
                // 单独挂载进容器的文件只能原地覆盖，会先清空，还可能断在一个汉字中间。
                let cut = |now: Vec<u8>| {
                    let part = |t: &String| t.len() > now.len() && t.as_bytes().starts_with(&now);
                    before.as_ref().is_none_or(|b| b.as_bytes() != now) && before.iter().chain(after).any(part)
                };
                if half && fs::read(p).is_ok_and(cut) {
                    put_text(p, before.as_deref())?;
                    return Ok(Outcome::Restored);
                }
                let now = read_text(p)?;
                if now == *before {
                    Outcome::Untouched
                } else if now == *after {
                    put_text(p, before.as_deref())?;
                    Outcome::Restored
                } else if let Some(clean) = now.as_ref().and_then(|now| take_back(before.as_deref(), after, now)) {
                    if now.as_ref() == Some(&clean) {
                        Outcome::Untouched
                    } else if clean == before.as_deref().unwrap_or_default() {
                        // 后来的改动都是我们自己做的，拿掉就和原来一样了。原来没有这个文件，也不留个空的。
                        put_text(p, before.as_deref())?;
                        Outcome::Restored
                    } else {
                        put_text(p, Some(&clean))?;
                        Outcome::Merged
                    }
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
                    let what = if occupied { "原位已经有了别的文件" } else { "现在指向别处" };
                    Outcome::Conflict(format!("{path} {what}，未自动还原"))
                }
            }
            Step::Move { from, to, .. } => match (fs::symlink_metadata(from).is_ok(), to.exists()) {
                (true, false) => Outcome::Untouched,
                (false, true) => match sys::move_dir(to, from) {
                    Ok(()) => Outcome::Restored,
                    Err(e) => Outcome::Conflict(format!("{path} 搬不回来（{e}），内容完好，在 {}", to.display())),
                },
                #[cfg(unix)]
                (true, true) if remains(from, to) => {
                    fs::remove_dir_all(from)?;
                    sys::move_dir(to, from)?;
                    Outcome::Restored
                }
                (_, false) => Outcome::Conflict(format!("{path} 的隔离副本已被清除，无法找回")),
                (true, true) => Outcome::Conflict(format!("{path} 已有新内容，隔离副本仍在 {}", to.display())),
            },
            Step::Registry { .. } => todo!("step3: 还原注册表原始键值与类型（含 REG_SZ / REG_EXPAND_SZ）"),
        })
    }
}

/// `part` 里的每个文件，`whole` 里都有一模一样的。
///
/// 搬到另一块磁盘是先复制、再删原来的，删到一半断电，留下的就是这样。
#[cfg(unix)]
fn remains(part: &Path, whole: &Path) -> bool {
    let stamp = |m: &fs::Metadata| Some(m.mtime());
    let look = |path| fs::symlink_metadata(path).map(|m| (m.file_type(), m.is_file().then(|| (m.len(), stamp(&m)))));
    let (Ok(a), Ok(b)) = (look(part), look(whole)) else { return false };
    let inner = || {
        fs::read_dir(part).is_ok_and(|mut d| d.all(|e| e.is_ok_and(|e| remains(&e.path(), &whole.join(e.file_name())))))
    };
    a == b && (!a.0.is_dir() || inner())
}

/// 用户或安装程序后来又改过的文件，不能拿旧内容盖掉，只退回我们那次写的。认不出哪些是我们写的，返回 None。
fn take_back(before: Option<&str>, after: &Option<String>, now: &str) -> Option<String> {
    let after = after.as_deref()?;
    if rc::attached(after) {
        Some(rc::take_back(before, after, now))
    } else if agents::written(after) {
        agents::take_back(before, now)
    } else {
        None
    }
}

/// 记录的先后。同一时刻的第二笔起，编号后面带着序号，按字面比会排到第一笔前面，撤销时就先退了旧的。
fn order(id: &str) -> (&str, u32) {
    match id.rsplit_once('-') {
        Some((time, n)) if time.contains('-') => (time, n.parse().unwrap_or(0)),
        _ => (id, 1),
    }
}

pub struct Journal {
    dir: PathBuf,
}

impl Journal {
    /// 目录等到第一次记账时才建：只是看看，不该留下东西。
    pub fn open(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn spare(&self) -> PathBuf {
        self.dir.join("spare")
    }

    /// 让出占住的那块空间，还原时好写文件。
    pub fn release(&self) {
        let _ = fs::remove_file(self.spare());
    }

    fn save(&self, record: &Record) -> Result<()> {
        state::write_json(&self.file(&record.id), record)?;
        sys::sync_dir(&self.dir);
        Ok(())
    }

    /// 已有的编号，从旧到新。
    fn ids(&self) -> Result<Vec<String>> {
        let dir = match fs::read_dir(&self.dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            dir => dir?,
        };
        let names = dir.flatten().filter_map(|e| e.file_name().into_string().ok());
        let mut ids: Vec<_> = names.filter_map(|name| Some(name.strip_suffix(".json")?.to_owned())).collect();
        ids.sort_by(|a, b| order(a).cmp(&order(b)));
        Ok(ids)
    }

    /// 从旧到新。
    pub fn list(&self) -> Result<Vec<Record>> {
        let remedy = "这次改动没法再自动撤销了；把它移到别处，其余的照常可用";
        let mut records = Vec::new();
        for id in self.ids()? {
            let Some(record) = state::read_json::<Record>(&self.file(&id), remedy)? else { continue };
            anyhow::ensure!(record.id == id, "改动记录的编号与文件名不符：{id}");
            #[cfg(windows)]
            if record.purging
                && record.status == Status::Done
                && let [Step::Move { to, .. }] = record.steps.as_slice()
                && fs::symlink_metadata(to).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                // 已原子移出，只差删除记录时断电。不能把正在清除的残片搬回去。
                continue;
            }
            records.push(record);
        }
        Ok(records)
    }

    #[cfg(windows)]
    pub fn purge_one(&self, dir: &Path, remove: impl FnOnce() -> Result<()>) -> Result<()> {
        let mut record = self
            .list()?
            .into_iter()
            .find(|r| r.status == Status::Done && matches!(r.steps.as_slice(), [Step::Move { to, .. }] if to == dir))
            .context("没有这份隔离记录")?;
        record.purging = true;
        self.save(&record)?;
        let result = remove();
        if fs::symlink_metadata(dir).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
            fs::remove_file(self.file(&record.id))?;
        } else {
            record.purging = false;
            self.save(&record)?;
        }
        result
    }

    /// 做到一半就停了的那一笔。
    pub fn stuck(&self) -> Result<Option<Record>> {
        Ok(self.list()?.into_iter().find(|r| r.status == Status::Applying))
    }

    /// 执行一组不需要验收的步骤。任何一步失败都全部退回；退不干净就留下记录，之后还能接着撤销。
    pub fn apply(&self, title: &str, steps: Vec<Step>) -> Result<Record> {
        let _hold = sys::hold();
        let mut record = self.begin(title, steps, Swaps::new())?;
        let run = |record: &mut Record| -> Result<()> {
            #[cfg(windows)]
            anyhow::ensure!(!sys::stopped(), "已取消改动");
            self.run(record)?;
            #[cfg(windows)]
            anyhow::ensure!(!sys::stopped(), "已取消改动");
            self.finish(record)
        };
        match run(&mut record) {
            Ok(()) => Ok(record),
            Err(e) => Err(match self.discard(record) {
                Ok(()) => e.context("没有做成，已全部还原"),
                Err(more) => e.context(format!("没有做成，{more:#}")),
            }),
        }
    }

    /// 只记账，还没有动手。之后依次 `run`、`finish`，不成就 `discard`；都没等到就断了电，会提醒用户撤销。
    pub fn begin(&self, title: &str, steps: Vec<Step>, defaults: Swaps) -> Result<Record> {
        if let Some(stuck) = self.stuck()? {
            bail!(stuck.unfinished());
        }
        for step in &steps {
            step.check()?;
        }
        fs::create_dir_all(&self.dir)?;
        // 启动脚本里可能写着令牌，记录里有它们的副本，不能让别的用户读到。
        #[cfg(unix)]
        fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))?;
        // 撤销靠编号分先后，新的一定要排在最后。一秒里可能有好几笔；换了时区、调过时钟，时间还会倒着走。
        let now = sys::stamp();
        let id = match self.ids()?.last().map(|id| order(id)) {
            Some((time, n)) if time >= now.as_str() => format!("{time}-{}", n + 1),
            _ => now,
        };
        let record = Record {
            id,
            title: title.to_owned(),
            status: Status::Applying,
            steps,
            defaults,
            #[cfg(windows)]
            purging: false,
        };
        self.save(&record)?;
        // 磁盘可能恰好在中途写满，而还原和收尾也要写文件。先占住一块，到时候让出来。
        let need = fs::metadata(self.file(&record.id))?.len() + 64 * 1024;
        if let Err(e) = sys::reserve(&self.spare(), need) {
            self.release();
            fs::remove_file(self.file(&record.id))?;
            return Err(e).context("磁盘空间不足，没有改动任何文件");
        }
        Ok(record)
    }

    /// 逐步执行，停在失败的那一步。
    pub fn run(&self, record: &mut Record) -> Result<()> {
        let failed = record.steps.iter().enumerate().find_map(|(i, step)| Some((i, step.run().err()?)));
        self.release();
        let Some((i, e)) = failed else { return Ok(()) };
        let what = format!("修改 {} 失败", record.steps[i].path().display());
        // 失败的那一步也可能做了一半，要一起退；后面的还没有动过。
        record.steps.truncate(i + 1);
        Err(e).context(what)
    }

    /// 验收过了，正式生效。
    pub fn finish(&self, record: &mut Record) -> Result<()> {
        record.status = Status::Done;
        self.save(record).context("更新记录失败")
    }

    /// 撤销同样先记下来再动手，断在半路才看得出没有做完。返回上次是不是就停在了半路。
    pub fn reopen(&self, record: &mut Record) -> bool {
        // 上次中途断电时可能留下。
        self.release();
        let half = record.status == Status::Applying;
        record.status = Status::Applying;
        // 磁盘写满时记不下来，不耽误撤销。
        let _ = self.save(record);
        half
    }

    /// 倒序撤销；返回每一步的结果。只有全部成功才标记为已撤销，否则记录里只留下没退回去的步骤，处理后可以再试。
    pub fn undo(&self, record: &mut Record, half: bool) -> Result<Vec<(PathBuf, Outcome)>> {
        let out = record.roll_back(half);
        self.save(record).context("文件已经处理完，但记录没能更新")?;
        Ok(out)
    }

    /// 隔离的副本已经彻底删除：对应的步骤不再可撤销，从记录里去掉。
    ///
    /// 留着的话，以后撤销会先摘掉原位的链接，再发现副本没了，反而弄坏还能用的路径。
    #[cfg(unix)]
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
            if let Outcome::Conflict(why) = step.revert(false)? {
                bail!(why);
            }
        }
        record.steps.retain(|s| !pick(s));
        self.save(record)
    }

    /// 整笔作废：全部退回，不留记录。退不干净时记录还在，可以处理后再撤销。
    pub fn discard(&self, mut record: Record) -> Result<()> {
        self.release();
        let out = record.roll_back(true);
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
    #[cfg(unix)]
    use std::{os::unix::fs::symlink, process::Command};

    #[cfg(unix)]
    fn setup(tag: &str) -> (PathBuf, Journal) {
        let dir = sys::temp_dir(tag);
        let journal = Journal::open(dir.join("journal"));
        (dir, journal)
    }
    #[cfg(unix)]
    fn undo(journal: &Journal, record: &mut Record) -> Vec<(PathBuf, Outcome)> {
        let half = journal.reopen(record);
        journal.undo(record, half).unwrap()
    }
    #[cfg(unix)]
    fn write(path: PathBuf, before: Option<&str>, after: &str) -> Step {
        Step::Write { path, before: before.map(Into::into), after: Some(after.into()), why: String::new() }
    }

    #[test]
    #[cfg(windows)]
    fn interrupted_purge_keeps_only_complete_recoverable_moves() -> Result<()> {
        let dir = sys::temp_dir("run");
        let j = Journal::open(dir.join("journal"));
        let from = dir.join("before");
        let to = dir.join("isolated");
        fs::create_dir(&from)?;
        let mut rec = j.apply("隔离", vec![Step::Move { from: from.clone(), to: to.clone(), why: "测试".into() }])?;
        assert!(j.purge_one(&to, || anyhow::bail!("占用")).is_err());
        assert!(!j.list()?[0].purging);
        fs::create_dir(&from)?;
        assert!(matches!(rec.steps[0].revert(false)?, Outcome::Conflict(_)));
        assert!(from.is_dir() && to.is_dir());
        rec.purging = true;
        j.save(&rec)?;
        assert_eq!(j.list()?.len(), 1);
        fs::rename(&to, dir.join("gone"))?;
        assert!(j.list()?.is_empty());
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn registry_step_preserves_raw_value_and_exact_reg_type_in_json() {
        use crate::win::registry::RegType;
        let root = RegRoot::redirected(r"HKCU\Software\codamend-test\journal").unwrap();
        let step = Step::registry(
            root.clone(),
            RegHive::Hkcu,
            "Environment",
            "Path",
            Some(RegValue::sz(r"%JAVA_HOME%\bin;C:\Tools")),
            Some(RegValue::expand_sz(r"%JAVA_HOME%\bin;C:\Tools")),
            Some(PathBuf::from(r"C:\Users\u\.codamend\journal\hkcu.reg")),
            "修正用户 Path 类型为 REG_EXPAND_SZ",
        );
        assert_eq!(step.path(), Path::new(r"HKCU\Environment\Path"));
        assert_eq!(step.why(), "修正用户 Path 类型为 REG_EXPAND_SZ");
        let json = serde_json::to_string_pretty(&step).unwrap();
        let loaded: Step = serde_json::from_str(&json).unwrap();
        let Step::Registry { root: r2, hive, before, after, .. } = loaded else {
            panic!("应反序列化为 Registry 步骤")
        };
        assert_eq!((r2, hive), (root, RegHive::Hkcu));
        assert_eq!(before.unwrap().kind, RegType::Sz);
        assert_eq!(after.unwrap().kind, RegType::ExpandSz);
    }

    #[cfg(unix)]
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
        let out = undo(&j, &mut rec);
        assert!(out.iter().all(|(_, o)| matches!(o, Outcome::Restored)));
        assert_eq!(fs::read_to_string(dir.join("a")).unwrap(), "1");
        assert!(!dir.join("new/file").exists());
        assert_eq!(fs::read_link(dir.join("l")).unwrap(), Path::new("/old"));
        assert_eq!(fs::read_link(dir.join("dead")).unwrap(), Path::new("/gone"));
        assert!(fs::symlink_metadata(dir.join("d")).unwrap().is_dir());
        // 再撤销一次不应有任何动作。
        assert!(undo(&j, &mut rec).iter().all(|(_, o)| matches!(o, Outcome::Untouched)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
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
        assert!(matches!(undo(&j, &mut rec)[0].1, Outcome::Conflict(_)));
        assert_eq!(fs::read_to_string(&path).unwrap(), "新文件");
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
    #[test]
    fn incomplete_rollback_says_so_and_can_be_resumed() {
        let (dir, j) = setup("partly");
        fs::create_dir(dir.join("d")).unwrap();
        let away = Step::Move { from: dir.join("d"), to: dir.join("q"), why: String::new() };
        let mut rec = j.begin("t", vec![away, write(dir.join("a"), None, "x")], Swaps::new()).unwrap();
        j.run(&mut rec).unwrap();
        // 验收期间有别的程序又建出了 d，第一步就搬不回来了。
        fs::create_dir(dir.join("d")).unwrap();
        fs::write(dir.join("d/new"), "").unwrap();
        let why = j.discard(rec).unwrap_err().to_string();
        assert!(why.contains("还原不完整") && !dir.join("a").exists(), "{why}");
        let mut rec = j.list().unwrap().remove(0);
        assert_eq!((rec.status, rec.steps.len()), (Status::Done, 1));
        fs::remove_dir_all(dir.join("d")).unwrap();
        undo(&j, &mut rec);
        assert!(rec.status == Status::Undone && dir.join("d").is_dir() && !dir.join("q").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
    #[test]
    fn later_edits_survive_undo_or_are_reported() {
        let (dir, j) = setup("merge");
        let rc_file = dir.join(".bashrc");
        let after = format!("alias a=b\n{}", rc::block("$HOME/.codamend/env.sh", false, rc::Spot::End));
        fs::write(&rc_file, "alias a=b\n").unwrap();
        fs::write(dir.join("plain"), "1").unwrap();
        let steps = vec![write(rc_file.clone(), Some("alias a=b\n"), &after), write(dir.join("plain"), Some("1"), "2")];
        let mut rec = j.apply("t", steps).unwrap();
        fs::write(&rc_file, after + "alias user=added\n").unwrap();
        fs::write(dir.join("plain"), "3").unwrap();
        let out = undo(&j, &mut rec);
        assert!(matches!(out[0].1, Outcome::Conflict(_)) && matches!(out[1].1, Outcome::Merged));
        assert_eq!(fs::read_to_string(&rc_file).unwrap(), "alias a=b\nalias user=added\n");
        assert_eq!(fs::read_to_string(dir.join("plain")).unwrap(), "3");
        assert_eq!(rec.status, Status::Done, "有冲突时不能谎称已撤销");
        assert_eq!(rec.steps.len(), 1, "只留下没退回去的那一步");
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
    #[test]
    fn a_file_cut_off_while_being_overwritten_in_place_is_restored() {
        let (dir, j) = setup("cut");
        let (file, old) = (dir.join(".bashrc"), "alias a=b\nexport TOKEN=1\n");
        let new =
            format!("{}{old}{}", rc::block("env.sh", false, rc::Spot::Top), rc::block("env.sh", false, rc::Spot::End));
        // 清空了还没写、写了一部分；撤销时写回原文，也可能断在半路。
        for half in ["", &new[..new.len() / 2], &old[..old.len() / 2]] {
            fs::write(&file, old).unwrap();
            let mut rec = j.begin("t", vec![write(file.clone(), Some(old), &new)], Swaps::new()).unwrap();
            fs::write(&file, half).unwrap();
            assert!(matches!(undo(&j, &mut rec)[0].1, Outcome::Restored));
            assert_eq!(fs::read_to_string(&file).unwrap(), old);
        }
        // 已经做完的，是用户自己删成这样的，不能把旧内容塞回去。
        let mut rec = j.apply("t", vec![write(file.clone(), Some(old), &new)]).unwrap();
        fs::write(&file, "").unwrap();
        undo(&j, &mut rec);
        assert_eq!(fs::read_to_string(&file).unwrap(), "");
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_move_cut_off_while_deleting_the_original_is_restored() {
        let (dir, j) = setup("half");
        let (from, to) = (dir.join("node"), dir.join("away/node"));
        for name in ["bin/node", "lib/a", "lib/b"] {
            fs::create_dir_all(from.join(name).parent().unwrap()).unwrap();
            fs::write(from.join(name), name).unwrap();
        }
        let keep = || Command::new("cp").arg("-a").arg(&from).arg(&to).status().unwrap().success();
        fs::create_dir(dir.join("away")).unwrap();
        assert!(keep());
        fs::remove_dir_all(from.join("bin")).unwrap();
        fs::remove_file(from.join("lib/a")).unwrap();
        let step = Step::Move { from: from.clone(), to: to.clone(), why: String::new() };
        let mut rec = Record {
            id: "x".into(),
            title: "t".into(),
            status: Status::Applying,
            steps: vec![step],
            defaults: Swaps::new(),
        };
        // 原位后来有了别的内容，就不是删剩下的，不能动。
        fs::write(from.join("mine"), "").unwrap();
        fs::create_dir(dir.join("away/.node.codamend-tmp-1")).unwrap();
        assert!(matches!(undo(&j, &mut rec)[0].1, Outcome::Conflict(_)));
        fs::remove_file(from.join("mine")).unwrap();
        assert!(matches!(undo(&j, &mut rec)[0].1, Outcome::Restored));
        assert!(["bin/node", "lib/a", "lib/b"].iter().all(|n| fs::read_to_string(from.join(n)).unwrap() == *n));
        assert_eq!(fs::read_dir(dir.join("away")).unwrap().count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    /// 撤销要倒着退，所以先后一步都不能错。
    #[cfg(unix)]
    #[test]
    fn records_keep_their_order_within_a_second_and_when_the_clock_goes_back() {
        let (dir, j) = setup("order");
        let titles = || j.list().unwrap().into_iter().map(|r| r.title).collect::<Vec<_>>();
        let all: Vec<String> = (0..12).map(|n| n.to_string()).collect();
        for title in &all {
            j.apply(title, vec![]).unwrap();
        }
        assert_eq!(titles(), all);
        // 旧版在同一秒里记的，也是这样编号的。
        let old = |id: &str| Record {
            id: id.into(),
            title: id.into(),
            status: Status::Done,
            steps: vec![],
            defaults: Swaps::new(),
        };
        for id in ["29990101-000000-2", "29990101-000000-10", "29990101-000000"] {
            j.save(&old(id)).unwrap();
        }
        // 那时的时钟比现在快。
        j.apply("后来的", vec![]).unwrap();
        j.apply("最后的", vec![]).unwrap();
        let want = ["29990101-000000", "29990101-000000-2", "29990101-000000-10", "后来的", "最后的"];
        assert_eq!(titles()[12..], want);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn interrupted_run_blocks_new_changes_until_undone() {
        let (dir, j) = setup("crash");
        fs::write(dir.join("a"), "2").unwrap();
        fs::write(dir.join("b"), "1").unwrap();
        fs::write(dir.join(".b.codamend-tmp-1"), "写到一半").unwrap();
        // 模拟执行完第一步后崩溃。
        let steps = vec![write(dir.join("a"), Some("1"), "2"), write(dir.join("b"), Some("1"), "2")];
        let (id, title, status) = ("x".into(), "t".into(), Status::Applying);
        j.save(&Record { id, title, status, steps, defaults: Swaps::new() }).unwrap();
        assert!(j.apply("next", vec![]).is_err());
        let mut rec = j.list().unwrap().remove(0);
        fs::write(dir.join("b"), "别人改的").unwrap();
        assert!(matches!(undo(&j, &mut rec)[0].1, Outcome::Conflict(_)));
        assert!(j.apply("next", vec![]).is_ok(), "剩下的冲突由用户处理，不能一直挡着后面的操作");
        fs::write(dir.join("b"), "1").unwrap();
        undo(&j, &mut rec);
        assert_eq!(rec.status, Status::Undone);
        assert_eq!(fs::read_to_string(dir.join("a")).unwrap(), "1");
        assert_eq!(fs::read_to_string(dir.join("b")).unwrap(), "1");
        assert!(!dir.join(".b.codamend-tmp-1").exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
