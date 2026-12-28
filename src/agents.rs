//! 写给 AI 编程代理的清单：本机已经有什么、去哪里用，省得每个新对话各装一套。
//!
//! 写进各家工具的全局规则文件，夹在两行标记之间，别的内容一个字不动。

use std::{
    cell::LazyCell,
    collections::HashSet,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{Result, bail};
use sha2::{Digest, Sha256};

use crate::{
    journal::{Journal, Record, Step},
    overview::Overview,
    shim,
    state::Ctx,
    sys,
};

mod discovery;
mod render;
mod scope;
mod session;

pub use discovery::{Target, paste_only, targets};
use render::TITLE;
#[cfg(any(windows, test))]
pub(crate) use render::clean;
pub use render::{inventory, prompt};
pub use scope::project_prompt;
pub use session::{codex_hook, session};

const OPEN: &str = "<!-- codamend:start -->";
/// 结束标记的开头，后面跟着上面那段内容的校验值，见 `seal`。
const CLOSE: &str = "<!-- codamend:end";

/// 我们写的那一段在文件里的情况。
#[derive(Debug, PartialEq)]
enum Found {
    Nothing,
    /// 从哪到哪；是不是原样，没有人改过里面的内容。
    Block {
        from: usize,
        to: usize,
        intact: bool,
    },
    /// 两行标记对不上：少了一行、多了一份，或者顺序反了。哪些是我们写的已经说不准，不能动。
    Torn,
}

/// 标记独占一行才算数：用户自己的规则里可能也会提到它们。
fn find(text: &str) -> Found {
    let (mut opens, mut closes) = (Vec::new(), Vec::new());
    let mut at = if text.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 };
    for line in text[at..].split_inclusive('\n') {
        let mark = line.trim();
        if mark == OPEN {
            opens.push((at, at + line.len()));
        } else if mark.starts_with(CLOSE) && mark.ends_with("-->") {
            closes.push((at, at + line.trim_end().len(), mark));
        }
        at += line.len();
    }
    match (opens.as_slice(), closes.as_slice()) {
        ([], []) => Found::Nothing,
        ([(from, body)], [(last, to, mark)]) if from < last => {
            Found::Block { from: *from, to: *to, intact: untouched(&text[*body..*last], mark) }
        }
        _ => Found::Torn,
    }
}

/// 0.1 版写的是固定的几条规则，结束标记里还没有校验值。这是 0.1.0 和 0.1.1 的。
const FIRST: [&str; 2] = ["31192ac3", "d96d6f62"];

/// 换行符和行尾的空白不算改动，编辑器和 git 会动它们。
fn sum(body: &str) -> String {
    let lines: Vec<&str> = body.lines().map(str::trim_end).collect();
    Sha256::digest(lines.join("\n")).iter().take(4).map(|b| format!("{b:02x}")).collect()
}

/// 结束标记，带着这段内容的校验值：有人在里面添过自己的规则就认得出来，不会悄悄盖掉。
fn seal(body: &str) -> String {
    format!("{CLOSE} {} -->", sum(body))
}

/// 从我们写进去到现在，没有人改过。
fn untouched(body: &str, mark: &str) -> bool {
    mark == seal(body) || mark == format!("{CLOSE} -->") && FIRST.contains(&sum(body).as_str())
}

pub fn written(text: &str) -> bool {
    matches!(find(text), Found::Block { .. })
}

/// 这个文件里有没有我们的清单。
pub fn is_on(file: &Path) -> bool {
    sys::read_text(file).is_some_and(|text| written(&text))
}

/// 去掉我们写的那一段，连同写入时前后各补的一个换行，见 `merge`。
fn cut(text: &str, from: usize, to: usize) -> String {
    let (head, tail) = (&text[..from], &text[to..]);
    let tail = tail.strip_prefix("\r\n").or_else(|| tail.strip_prefix('\n')).unwrap_or(tail);
    let short = head.strip_suffix("\r\n").or_else(|| head.strip_suffix('\n')).unwrap_or(head);
    // 前面那个空行可能已经被人删了，再去掉一个换行，前后两行就连在一起了。
    let spare = short.is_empty() || short.ends_with('\n') || tail.is_empty();
    format!("{}{tail}", if spare { short } else { head })
}

/// 撤销一次写入：去掉我们写的那一段，之前写过的换回那时的，别的内容都不动。
/// 里面的内容被人改过，或者说不准哪些是我们写的，返回 None。
pub fn take_back(before: Option<&str>, now: &str) -> Option<String> {
    let (from, to) = match find(now) {
        Found::Nothing => return Some(now.to_owned()),
        Found::Block { from, to, intact: true } => (from, to),
        _ => return None,
    };
    if let Some(old) = before
        && let Found::Block { from: x, to: y, .. } = find(old)
    {
        return Some(format!("{}{}{}", &now[..from], &old[x..y], &now[to..]));
    }
    let clean = cut(now, from, to);
    // 0.1 版在前面补的空行数目不固定。只差末尾的换行，就是原来那份。
    let same = |old: &&str| old.trim_end_matches(['\r', '\n']) == clean.trim_end_matches(['\r', '\n']);
    Some(before.filter(same).map_or_else(|| clean.clone(), str::to_owned))
}

/// 把清单放进已有文件，之前写过就原地更新。两行标记对不上时不敢动，返回 None。
fn merge(text: &str, block: &str) -> Option<String> {
    match find(text) {
        Found::Torn => None,
        Found::Block { from, to, .. } => Some(format!("{}{block}{}", &text[..from], &text[to..])),
        Found::Nothing if text.is_empty() => Some(format!("{block}\n")),
        // 不管原来怎么结尾，都固定补一个换行，拿掉的时候才能一字不差地还原。
        Found::Nothing => Some(format!("{text}\n{block}\n")),
    }
}

fn block(ctx: &Ctx, o: &Overview) -> String {
    let body = prompt(ctx, o);
    format!("{OPEN}\n{body}{}", seal(&body))
}

const TORN: &str = "里面的两行标记对不上，分不清哪些是清单、哪些是你写的。\
                    把 codamend:start 到 codamend:end 的那一段删掉，再运行一次";

/// 规则文件现在的内容，还没有这个文件是 None。不该动它时说明原因。
fn read(path: &Path) -> Result<Option<String>, String> {
    match fs::metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => match fs::read_link(path) {
            Ok(to) => Err(format!("它是个链接，指向的 {} 已经不在了", to.display())),
            Err(_) => Ok(None),
        },
        Ok(meta) if !meta.is_file() => Err("它不是普通文件".into()),
        Ok(meta) if meta.permissions().readonly() => Err("它是只读的".into()),
        _ => fs::read_to_string(path).map(Some).map_err(|e| match e.kind() {
            ErrorKind::InvalidData => "里面有不是 UTF-8 编码的内容".into(),
            _ => format!("打不开：{e}"),
        }),
    }
}

/// 一次写入或拿掉的结果。一个文件动不了，不影响别的。
#[derive(Default)]
pub struct Outcome {
    /// 改了哪些，可以撤销。什么都不用改就是 None。
    pub record: Option<Record>,
    /// 没有动的，和原因。
    pub skipped: Vec<(PathBuf, String)>,
    /// 清单里有别人改过的内容，这次一起换掉了。
    pub edited: Vec<PathBuf>,
}

impl Outcome {
    fn apply(mut self, ctx: &Ctx, title: &str, steps: Vec<Step>) -> Result<Self> {
        if !steps.is_empty() {
            self.record = Some(Journal::open(ctx.layout.journal()).apply(title, steps)?);
        }
        Ok(self)
    }
}

/// 把清单写进这些文件，记一笔账，可以撤销。已经是最新的不动。
pub fn write(ctx: &mut Ctx, o: &Overview, files: &[PathBuf]) -> Result<Outcome> {
    let _lock = ctx.begin()?;
    // 清单里要写怎么查最新的，那个程序得一直在。
    shim::install_self(ctx)?;
    let block = block(ctx, o);
    let (mut out, mut steps) = (Outcome::default(), Vec::new());
    for path in files {
        let before = match read(path) {
            Ok(before) => before,
            Err(why) => {
                out.skipped.push((path.clone(), why));
                continue;
            }
        };
        let text = before.as_deref().unwrap_or_default();
        let Some(after) = merge(text, &block) else {
            out.skipped.push((path.clone(), TORN.into()));
            continue;
        };
        if before.is_none() || !same(text, &after) {
            if matches!(find(text), Found::Block { intact: false, .. }) {
                out.edited.push(path.clone());
            }
            steps.push(Step::Write {
                path: path.clone(), before, after: Some(after), why: "写入给 AI 的清单".into()
            });
        }
    }
    let known: HashSet<&PathBuf> = o.tools.iter().map(|t| &t.file).collect();
    let done = files.iter().filter(|f| !out.skipped.iter().any(|(path, _)| path == *f));
    let more = done.filter(|f| !known.contains(f)).cloned();
    let before = ctx.state.told.len();
    ctx.state.told.extend(more);
    if ctx.state.told.len() != before {
        ctx.save()?;
    }
    out.apply(ctx, "给 AI 的清单", steps)
}

/// 从这些文件里拿掉清单。
pub fn remove(ctx: &mut Ctx, files: &[PathBuf]) -> Result<Outcome> {
    let _lock = ctx.begin()?;
    let list = Journal::open(ctx.layout.journal()).list()?;
    let made = |path: &Path| {
        let mut steps = list.iter().flat_map(|r| &r.steps);
        steps.any(|s| matches!(s, Step::Write { path: p, before: None, .. } if p == path)) && !path.is_symlink()
    };
    let (mut out, mut steps) = (Outcome::default(), Vec::new());
    for path in files {
        let text = match read(path) {
            Ok(text) => text.unwrap_or_default(),
            Err(why) => {
                out.skipped.push((path.clone(), why));
                continue;
            }
        };
        match find(&text) {
            Found::Nothing => {}
            Found::Torn => out.skipped.push((path.clone(), TORN.into())),
            Found::Block { from, to, intact } => {
                if !intact {
                    out.edited.push(path.clone());
                }
                let after = cut(&text, from, to);
                // 当初没有这个文件，是我们建的：拿空了就整个删掉。留个空的，会盖住工具本来要读的另一份。
                let after = Some(after).filter(|text| !text.is_empty() || !made(path));
                let why = "拿掉给 AI 的清单".into();
                steps.push(Step::Write { path: path.clone(), before: Some(text), after, why });
            }
        }
    }
    out.apply(ctx, "拿掉给 AI 的清单", steps)
}

/// 可能写着清单的文件。
fn places<'a>(ctx: &'a Ctx, o: &'a Overview) -> impl Iterator<Item = &'a PathBuf> {
    o.tools.iter().map(|t| &t.file).chain(&ctx.state.told)
}

/// 写着清单的文件。
pub fn told(ctx: &Ctx, o: &Overview) -> Vec<PathBuf> {
    places(ctx, o).filter(|f| is_on(f)).cloned().collect()
}

/// 写着清单、却不会自动更新的原因。
pub fn stuck(file: &Path) -> Option<String> {
    let text = String::from_utf8_lossy(&sys::read_file(file)?).into_owned();
    match find(&text) {
        Found::Nothing => None,
        Found::Torn => Some(TORN.into()),
        Found::Block { intact: false, .. } => Some("清单里的内容被改过，怕盖掉别人写的，不再自动更新".into()),
        Found::Block { .. } => read(file).err(),
    }
}

/// 写着清单、却没法自动更新的文件，和原因。
pub fn held(ctx: &Ctx, o: &Overview) -> Vec<(PathBuf, String)> {
    places(ctx, o).filter_map(|file| Some((file.clone(), stuck(file)?))).collect()
}

/// 本机的环境变了，更新已经写出去的清单，返回换过的文件。
///
/// 只是看一眼也会走到这里，又不记账，所以只动我们写的原样；有人改过的留给 `stuck` 去说。
pub fn refresh(ctx: &Ctx, o: &Overview) -> Vec<PathBuf> {
    // 真机只读对账也会运行 scan 和 agents，不能借此刷新真实规则文件。
    #[cfg(windows)]
    if sys::env("CODAMEND_NO_REFRESH").is_some() {
        return Vec::new();
    }
    if ctx.refuse_sudo().is_err() {
        return Vec::new();
    }
    // 没有授权过的规则文件时，无需解析工具路径和整理包清单。
    let block = LazyCell::new(|| block(ctx, o));
    let update = |file: &&PathBuf| {
        let Ok(Some(text)) = read(file) else { return false };
        refresh_text(&text, || block.as_str()).is_some_and(|new| sys::write_file(file, &new).is_ok())
    };
    places(ctx, o).filter(update).cloned().collect()
}

/// 只有在原有标记区间完好无损（校验值吻合）且除日期外内容确有变化时，才生成替换后的新全文。
fn refresh_text<'a>(text: &str, block: impl FnOnce() -> &'a str) -> Option<String> {
    let Found::Block { from, to, intact: true } = find(text) else { return None };
    let new = format!("{}{}{}", &text[..from], block(), &text[to..]);
    (!same(text, &new)).then_some(new)
}

/// 除了盘点日期都一样。只有日期不同时不值得改别人的文件。
fn same(a: &str, b: &str) -> bool {
    let body = |text: &str| -> Vec<String> {
        // 结束标记里的校验值随日期变，只有没改过的才可以忽略它。
        let whole = !matches!(find(text), Found::Block { intact: false, .. });
        let dull = |l: &&str| !l.starts_with(TITLE) && !(whole && l.trim().starts_with(CLOSE));
        text.lines().filter(dull).map(str::to_owned).collect()
    };
    body(a) == body(b)
}

/// 命令行给出的文件，没给就是本机所有的 AI 工具。
pub fn files(o: &Overview, file: Option<PathBuf>) -> Result<Vec<PathBuf>> {
    if let Some(file) = file {
        #[cfg(unix)]
        let fallback = PathBuf::from("/");
        #[cfg(windows)]
        let fallback = PathBuf::from(r"C:\");
        let here = std::env::current_dir().unwrap_or(fallback);
        return Ok(vec![here.join(file)]);
    }
    if o.tools.is_empty() {
        bail!("没有找到 Claude Code、Codex 这类工具的配置目录。写明文件：codamend agents --write <规则文件>");
    }
    Ok(o.tools.iter().map(|t| t.file.clone()).collect())
}

#[cfg(test)]
mod tests;
