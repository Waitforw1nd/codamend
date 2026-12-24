//! 分析并改写 shell 启动脚本。
//!
//! 启动脚本是代码，不是数据，所以守三条线：
//! 1. 只处理自成一句、处于顶层的简单语句；整个文件有一处看不懂，就一行都不改，只加接入块。
//! 2. 停用的行换成 `:` 空操作并保留原文，放在任何位置都不破坏语法，也随时能还原。
//! 3. 改完用对应 shell 的语法检查过一遍再落盘。

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use crate::{probe::ShellKind, sys, table::Table};

const OPEN: &str = "# >>> codamend >>>";
const CLOSE: &str = "# <<< codamend <<<";
const OFF: &str = ": # codamend-off: ";
const ADD: &str = " # codamend-add";

/// 指向某个目录的常见变量；目录没了，变量只会误导别的工具。
const POINTERS: &[&str] = &[
    "JAVA_HOME",
    "JDK_HOME",
    "JRE_HOME",
    "GOROOT",
    "NVM_DIR",
    "PYENV_ROOT",
    "NODENV_ROOT",
    "JENV_ROOT",
    "GOENV_ROOT",
    "VOLTA_HOME",
    "SDKMAN_DIR",
    "ASDF_DIR",
    "MAVEN_HOME",
    "M2_HOME",
    "GRADLE_HOME",
    "NODE_PATH",
    "PYTHONPATH",
];

/// 旧版本管理器的加载语句特征，仅在用户要求停用时处理。conda 兼管环境，不在此列。
const LOADERS: &[(&str, &[&str])] = &[
    ("nvm", &["/nvm.sh", "NVM_DIR/bash_completion", ".nvm/bash_completion"]),
    ("fnm", &["fnm env"]),
    ("nodenv", &["nodenv init"]),
    ("pyenv", &["pyenv init", "pyenv virtualenv-init"]),
    ("jenv", &["jenv init"]),
    ("goenv", &["goenv init"]),
    ("volta", &["VOLTA_HOME/bin", ".volta/bin"]),
    ("sdkman", &["sdkman-init.sh"]),
    ("asdf", &["/asdf.sh", ".asdf/shims", "ASDF_DATA_DIR"]),
    ("mise", &["mise activate"]),
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Flaw {
    DeadPath,
    DeadSource,
    DeadEval,
    DeadVar,
    /// PYTHONHOME 这类全局设置必然弄坏其他版本。
    Poison,
    Duplicate,
    /// PATH 被整体覆盖，连系统目录都丢了。
    Clobber,
    Loader,
}

#[derive(Clone, Debug)]
pub struct Issue {
    /// 从 0 开始的行号。
    pub line: usize,
    pub flaw: Flaw,
    pub text: String,
    pub detail: String,
    /// 停用后补上的新写法。
    pub replace: Option<String>,
}

pub struct Rc {
    pub path: PathBuf,
    pub shell: ShellKind,
    /// 文件不存在时为空。
    pub text: Option<String>,
    /// 接入块除末尾外是否还要放在开头。
    pub top: bool,
    /// 原文件本身就过不了语法检查。
    pub broken: bool,
}

/// 判断一行是否失效所依据的事实，全部来自真实启动过一次的 shell。
#[derive(Default)]
pub struct Evidence {
    pub vars: BTreeMap<String, String>,
    pub known: Table,
    /// 启动时打印过的错误。
    pub errors: Vec<String>,
}

/// 某个 shell 需要接入的全部启动脚本。
pub fn files(shell: ShellKind, home: &Path, env: &BTreeMap<String, String>) -> Vec<Rc> {
    let base = |var: &str, or: PathBuf| env.get(var).filter(|v| !v.is_empty()).map_or(or, PathBuf::from);
    let paths: Vec<PathBuf> = match shell {
        ShellKind::Bash => {
            // 登录时 bash 只读第一个存在的；图形会话读 .profile，所以两者都要接入。
            let first = [".bash_profile", ".bash_login"].iter().map(|f| home.join(f)).find(|p| p.exists());
            let profile = home.join(".profile");
            let keep = first.is_none() || profile.exists();
            [Some(home.join(".bashrc")), first, keep.then_some(profile)].into_iter().flatten().collect()
        }
        ShellKind::Zsh => {
            let dir = base("ZDOTDIR", home.to_owned());
            [".zshenv", ".zprofile", ".zshrc"].iter().map(|f| dir.join(f)).collect()
        }
        ShellKind::Fish => vec![base("XDG_CONFIG_HOME", home.join(".config")).join("fish/config.fish")],
        ShellKind::Sh => vec![home.join(".profile")],
    };
    paths
        .into_iter()
        .filter_map(|path| {
            let text = match fs::read(&path) {
                // 不是 UTF-8 的文件无法保证原样写回，不碰。
                Ok(bytes) => Some(String::from_utf8(bytes).ok()?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => return None,
            };
            let body = text.as_deref().unwrap_or_default();
            let broken = !syntax_ok(shell, body);
            // 非交互时提前 return 的守卫会让末尾的接入块失效，`ssh 主机 命令` 就是这种情况。
            let top = broken || (path.ends_with(".bashrc") && has_guard(body));
            Some(Rc { path, shell, text, top, broken })
        })
        .collect()
}

pub fn syntax_ok(shell: ShellKind, text: &str) -> bool {
    let Some(exe) = shell.find() else { return true };
    let dir = sys::temp_dir("syntax");
    let file = dir.join("rc");
    let ok = fs::write(&file, text).is_err()
        || sys::capture(Command::new(exe).arg("-n").arg(&file), Duration::from_secs(5)).is_none_or(|o| o.ok);
    let _ = fs::remove_dir_all(dir);
    ok
}

fn has_guard(text: &str) -> bool {
    text.lines().take(60).map(str::trim).any(|l| {
        !l.starts_with('#') && l.contains("return") && (l.contains("$-") || l.contains("PS1") || l.starts_with("*)"))
    })
}

/// 每行开头的词法状态。
#[derive(Clone, Copy, PartialEq)]
struct Mark {
    /// if/for/case/函数体的嵌套层数。
    depth: i32,
    /// 位于跨行引号、续行、括号或 heredoc 内部。
    inside: bool,
}

/// 只识别足够判断“这一行是否独立成句”的语法；结构对不上就返回 None。
fn layout(text: &str) -> Option<Vec<Mark>> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut marks = Vec::with_capacity(lines.len() + 1);
    let (mut depth, mut parens) = (0i32, 0i32);
    let mut quote: Option<u8> = None;
    let mut cont = false;
    // cmd：下一个词处于命令位置；naming：刚读过 function，下一个词是函数名。
    let (mut cmd, mut naming) = (true, false);
    let mut i = 0;
    while i < lines.len() {
        marks.push(Mark { depth, inside: quote.is_some() || cont || parens > 0 });
        cont = false;
        let b = lines[i].as_bytes();
        let mut word: Vec<u8> = Vec::new();
        let mut heredocs: Vec<(String, bool)> = Vec::new();
        let mut j = 0;
        loop {
            let c = b.get(j).copied();
            let ends_word = quote.is_none()
                && matches!(c, None | Some(b' ' | b'\t' | b'\r' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>'));
            if ends_word && !word.is_empty() {
                let w = std::mem::take(&mut word);
                if cmd {
                    match w.as_slice() {
                        b"if" | b"case" | b"for" | b"while" | b"until" | b"select" | b"{" => depth += 1,
                        b"fi" | b"esac" | b"done" | b"}" => depth -= 1,
                        _ => {}
                    }
                    if depth < 0 {
                        return None;
                    }
                    naming = w == b"function";
                    cmd = matches!(
                        w.as_slice(),
                        b"if" | b"while" | b"until" | b"then" | b"do" | b"else" | b"elif" | b"{" | b"}" | b"!"
                    );
                } else if naming {
                    (cmd, naming) = (true, false);
                }
            }
            let Some(c) = c else { break };
            match (quote, c) {
                (Some(b'"'), b'\\') => j += 1,
                (Some(q), _) if c == q => quote = None,
                (Some(_), _) => {}
                (None, b'\\') if j + 1 == b.len() => cont = true,
                (None, b'\\') => {
                    word.push(b'\\');
                    j += 1;
                }
                (None, b'\'' | b'"') => {
                    quote = Some(c);
                    word.push(c);
                }
                (None, b'#') if word.is_empty() => break,
                (None, b';' | b'&' | b'|') => cmd = true,
                (None, b'(') => {
                    parens += 1;
                    cmd = true;
                }
                (None, b')') => {
                    // case 的模式只有右括号。
                    parens = (parens - 1).max(0);
                    cmd = true;
                }
                (None, b'<') if parens == 0 && b.get(j + 1) == Some(&b'<') && b.get(j + 2) != Some(&b'<') => {
                    let rest = lines[i].get(j + 2..)?;
                    let dash = rest.starts_with('-');
                    let tag: String = rest
                        .trim_start_matches('-')
                        .trim_start()
                        .chars()
                        .take_while(|c| !c.is_whitespace() && !";&|<>)".contains(*c))
                        .filter(|c| !"'\"\\".contains(*c))
                        .collect();
                    if tag.is_empty() {
                        return None;
                    }
                    heredocs.push((tag, dash));
                    j += 1;
                }
                (None, b'<') if b.get(j + 1) == Some(&b'<') => j += 2,
                (None, b' ' | b'\t' | b'\r' | b'<' | b'>') => {}
                (None, _) => word.push(c),
            }
            j += 1;
        }
        if quote.is_none() && !cont {
            cmd = true;
        }
        for (tag, dash) in heredocs {
            loop {
                i += 1;
                let line = *lines.get(i)?;
                marks.push(Mark { depth, inside: true });
                if (if dash { line.trim_start_matches('\t') } else { line }) == tag {
                    break;
                }
            }
        }
        i += 1;
    }
    let end = Mark { depth, inside: quote.is_some() || cont || parens > 0 };
    marks.push(end);
    (end == Mark { depth: 0, inside: false }).then_some(marks)
}

enum Stmt {
    Set {
        name: String,
        value: String,
    },
    Source(String),
    /// `eval "$(命令 ...)"` 里的命令名。
    Eval(String),
}

/// 拆出一条简单命令的各个词并去掉引号；含管道、重定向、命令替换的一律放弃。
fn words(line: &str) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    let mut cur: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut it = line.trim().trim_end_matches(';').chars().peekable();
    while let Some(c) = it.next() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            // 单引号里的 $ 不展开，与后面的展开规则不符，直接放弃。
            (Some('\''), '$') | (_, '`') => return None,
            (Some('\''), _) => cur.get_or_insert_default().push(c),
            (_, '$') if it.peek() == Some(&'(') => return None,
            (_, '\\') => match it.next()? {
                '$' => return None,
                next => cur.get_or_insert_default().push(next),
            },
            (Some(_), _) => cur.get_or_insert_default().push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                cur.get_or_insert_default();
            }
            (None, '#') if cur.is_none() => break,
            (None, ';' | '&' | '|' | '<' | '>' | '(' | ')') => return None,
            (None, _) if c.is_whitespace() => out.extend(cur.take()),
            (None, _) => cur.get_or_insert_default().push(c),
        }
    }
    out.extend(cur);
    (quote.is_none() && !out.is_empty()).then_some(out)
}

fn statement(line: &str) -> Option<Stmt> {
    let t = line.trim();
    if let Some(rest) = t.strip_prefix("eval ") {
        let body = rest.split(" #").next()?.trim().trim_matches('"');
        let inner = body
            .strip_prefix("$(")
            .and_then(|b| b.strip_suffix(')'))
            .or_else(|| body.strip_prefix('`').and_then(|b| b.strip_suffix('`')))?;
        if inner.contains([';', '|', '&', '<', '>', '(', '`']) {
            return None;
        }
        return Some(Stmt::Eval(inner.split_whitespace().next()?.trim_matches('"').to_owned()));
    }
    let mut w = words(t)?;
    if matches!(w[0].as_str(), "source" | ".") && w.len() >= 2 {
        return Some(Stmt::Source(w.swap_remove(1)));
    }
    if w[0] == "export" {
        w.remove(0);
    }
    let [one] = w.as_slice() else { return None };
    let (name, value) = one.split_once('=')?;
    let ident = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    ident.then(|| Stmt::Set { name: name.to_owned(), value: value.to_owned() })
}

/// 展开 `~`、`$VAR`、`${VAR}`；遇到未知变量或复杂写法返回 None，表示无法判断。
fn expand(text: &str, vars: &BTreeMap<String, String>) -> Option<String> {
    let mut out = String::new();
    let mut rest = text;
    if let Some(r) = rest.strip_prefix('~') {
        if !r.is_empty() && !r.starts_with('/') {
            return None;
        }
        out.push_str(vars.get("HOME")?);
        rest = r;
    }
    while let Some((plain, after)) = rest.split_once('$') {
        out.push_str(plain);
        let (name, tail) = match after.strip_prefix('{') {
            Some(b) => b.split_once('}')?,
            None => {
                let end = after.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(after.len());
                after.split_at(end)
            }
        };
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return None;
        }
        out.push_str(vars.get(name)?);
        rest = tail;
    }
    out.push_str(rest);
    Some(out)
}

/// 路径确实不存在。可移动介质可能只是没插上，不算。
pub fn gone(path: &str) -> bool {
    let removable = ["/mnt/", "/media/", "/run/media/", "/Volumes/"].iter().any(|p| path.starts_with(p));
    path.starts_with('/') && !removable && !Path::new(path).exists()
}

#[derive(Default)]
pub struct Analysis {
    pub issues: Vec<Issue>,
    /// 结构无法可靠识别，只能加接入块。
    pub opaque: bool,
}

/// `retire` 是用户要求停用的旧管理器，`all` 表示全部。
pub fn analyze(rc: &Rc, ev: &Evidence, retire: &[String]) -> Analysis {
    let text = rc.text.as_deref().unwrap_or_default();
    if rc.shell == ShellKind::Fish || rc.broken {
        return Analysis { opaque: rc.broken, ..Default::default() };
    }
    let Some(marks) = layout(text) else { return Analysis { opaque: true, ..Default::default() } };
    let mut vars = ev.vars.clone();
    let mut issues: Vec<Issue> = Vec::new();
    // 重复语句的归并键 → (行号, 保留最后一个还是第一个)
    let mut repeats: BTreeMap<String, (Vec<usize>, bool)> = BTreeMap::new();
    let lines: Vec<&str> = text.split('\n').collect();
    let mut ours = false;
    for (n, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.starts_with(OPEN) {
            ours = true;
        }
        if ours {
            ours = !t.starts_with(CLOSE);
            continue;
        }
        if t.is_empty() || t.starts_with('#') || t.starts_with(": #") || t.ends_with(ADD.trim_start()) {
            continue;
        }
        let whole = !marks[n].inside && !marks[n + 1].inside && marks[n].depth == marks[n + 1].depth;
        let mut add = |flaw, detail: String, replace| {
            issues.push(Issue { line: n, flaw, text: t.to_owned(), detail, replace });
        };
        let loader = LOADERS.iter().find(|(_, sigs)| sigs.iter().any(|s| t.contains(s)));
        if let Some((name, _)) = loader.filter(|(name, _)| whole && retire.iter().any(|r| r == name || r == "all")) {
            add(Flaw::Loader, format!("不再由 {name} 接管 shell"), None);
            continue;
        }
        if !whole || marks[n].depth != 0 {
            continue;
        }
        match statement(line) {
            Some(Stmt::Set { name, value }) if name == "PATH" => {
                path_statement(&value, &vars, &mut add, |key, last| {
                    repeats.entry(key).or_insert((Vec::new(), last)).0.push(n);
                });
            }
            Some(Stmt::Set { name, value }) => {
                let full = expand(&value, &vars);
                if name == "PYTHONHOME" && !value.is_empty() {
                    add(Flaw::Poison, "会让其他版本的 Python 找不到标准库".into(), None);
                } else if POINTERS.contains(&name.as_str())
                    && let Some(dirs) = &full
                    && !dirs.is_empty()
                    && dirs.split(':').filter(|d| !d.is_empty()).all(gone)
                {
                    add(Flaw::DeadVar, format!("{name} 指向的 {dirs} 已不存在"), None);
                }
                if let Some(v) = full {
                    vars.insert(name, v);
                }
            }
            Some(Stmt::Source(file)) => {
                if let Some(p) = expand(&file, &vars) {
                    if gone(&p) {
                        add(Flaw::DeadSource, format!("{p} 已不存在，每次启动都会报错"), None);
                    } else {
                        repeats.entry(format!("source {p}")).or_insert((Vec::new(), true)).0.push(n);
                    }
                }
            }
            Some(Stmt::Eval(cmd)) => {
                let missing = match expand(&cmd, &vars) {
                    Some(p) if p.contains('/') => gone(&p),
                    // 可能是用户自己定义的函数，必须有真实的启动报错作证才算失效。
                    Some(name) => {
                        !ev.known.contains_key(&name) && ev.errors.iter().any(|e| e.contains(&format!("{name}:")))
                    }
                    None => false,
                };
                if missing {
                    add(Flaw::DeadEval, format!("找不到命令 {cmd}，每次启动都会报错"), None);
                } else {
                    repeats.entry(t.to_owned()).or_insert((Vec::new(), true)).0.push(n);
                }
            }
            None => {}
        }
    }
    for (mut at, keep_last) in repeats.into_values().filter(|(at, _)| at.len() > 1) {
        let kept = if keep_last { at.pop() } else { Some(at.remove(0)) }.unwrap_or_default();
        issues.extend(at.into_iter().map(|line| Issue {
            line,
            flaw: Flaw::Duplicate,
            text: lines[line].trim().to_owned(),
            detail: format!("与第 {} 行重复", kept + 1),
            replace: None,
        }));
    }
    // 还有别处引用的变量不能停用：`$JAVA_HOME/bin` 会塌成 `/bin`，悄悄改变查找顺序。
    let off: Vec<usize> = issues.iter().map(|i| i.line).collect();
    issues.retain(|i| {
        let name = i.text.trim_start_matches("export ").split('=').next().unwrap_or_default();
        let used = |(n, l): (usize, &&str)| {
            !off.contains(&n)
                && !l.trim_start().starts_with('#')
                && (l.contains(&format!("${name}")) || l.contains(&format!("${{{name}")))
        };
        i.flaw != Flaw::DeadVar || !lines.iter().enumerate().any(used)
    });
    issues.sort_by_key(|i| i.line);
    Analysis { issues, opaque: false }
}

fn path_statement(
    value: &str,
    vars: &BTreeMap<String, String>,
    add: &mut impl FnMut(Flaw, String, Option<String>),
    mut repeat: impl FnMut(String, bool),
) {
    let parts: Vec<&str> = value.split(':').collect();
    let own = |p: &str| matches!(p, "$PATH" | "${PATH}");
    let Some(at) = parts.iter().position(|p| own(p)) else {
        // 完全没有引用原来的 PATH：是整体覆盖。写全了系统目录的属于有意为之。
        let dirs: Option<Vec<String>> = parts.iter().map(|p| expand(p, vars)).collect();
        if !value.contains("PATH")
            && let Some(dirs) = dirs
            && dirs.iter().all(|d| d.starts_with('/'))
            && !dirs.iter().any(|d| d == "/usr/bin" || d == "/bin")
        {
            let kept = parts.iter().map(|p| p.strip_prefix('~').map_or(p.to_string(), |r| format!("$HOME{r}")));
            let fixed = format!("export PATH=\"{}:$PATH\"", kept.collect::<Vec<_>>().join(":"));
            add(Flaw::Clobber, "整个 PATH 被覆盖，之前加入的目录和系统命令全部丢失".into(), Some(fixed));
        }
        return;
    };
    if parts.iter().filter(|p| own(p)).count() != 1 {
        return;
    }
    let dirs: Option<Vec<String>> =
        parts.iter().map(|p| if own(p) { Some("$PATH".into()) } else { expand(p, vars) }).collect();
    let Some(dirs) = dirs else { return };
    let added: Vec<&String> = dirs.iter().filter(|d| *d != "$PATH").collect();
    if added.is_empty() || added.iter().any(|d| !d.starts_with('/')) {
        return;
    }
    if added.iter().all(|d| gone(d)) {
        let list = added.iter().map(|d| d.as_str()).collect::<Vec<_>>().join("、");
        add(Flaw::DeadPath, format!("{list} 已不存在"), None);
    } else if at == 0 || at == parts.len() - 1 {
        // 往前加的以最后一次为准，往后加的以第一次为准，这样停用重复行不改变查找顺序。
        repeat(format!("path {}", dirs.join(":")), at != 0);
    }
}

/// 接入块。用 `if` 而不是 `&&`：目录被手工删掉时不留下失败的退出码。
pub fn block(env_file: &str, fish: bool) -> String {
    let load = if fish {
        format!("if test -f \"{env_file}\"; source \"{env_file}\"; end")
    } else {
        format!("if [ -f \"{env_file}\" ]; then . \"{env_file}\"; fi")
    };
    format!("{OPEN} 由 codamend 管理，撤销请运行 codamend undo\n{load}\n{CLOSE}\n")
}

/// 停用有问题的行并放入接入块。已有的接入块会先移除，重复执行结果不变。
pub fn edit(rc: &Rc, issues: &[Issue], block: &str) -> String {
    let original = rc.text.as_deref().unwrap_or_default();
    // 问题行号基于原文，去掉旧接入块后行号会变，先换算。
    let moved = line_map(original);
    let mut out = String::with_capacity(original.len() + 256);
    for (n, line) in without_blocks(original).split_inclusive('\n').enumerate() {
        let Some(issue) = issues.iter().find(|i| moved.get(i.line) == Some(&Some(n))) else {
            out.push_str(line);
            continue;
        };
        let (body, end) = line.strip_suffix('\n').map_or((line, ""), |b| (b, "\n"));
        let indent = &body[..body.len() - body.trim_start().len()];
        out.push_str(&format!("{indent}{OFF}{}{end}", body.trim_start()));
        if let Some(new) = &issue.replace {
            let gap = if end.is_empty() { "\n" } else { "" };
            out.push_str(&format!("{gap}{indent}{new}{ADD}\n"));
        }
    }
    if rc.top {
        let at = if out.starts_with("#!") { out.find('\n').map_or(out.len(), |i| i + 1) } else { 0 };
        out.insert_str(at, block);
    }
    if !rc.broken {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(block);
    }
    out
}

/// 原文行号 → 去掉接入块之后的行号。
fn line_map(text: &str) -> Vec<Option<usize>> {
    let (mut inside, mut next) = (false, 0);
    text.split('\n')
        .map(|l| {
            let skip = inside || l.trim_start().starts_with(OPEN);
            inside = skip && !l.trim_start().starts_with(CLOSE);
            (!skip).then(|| {
                next += 1;
                next - 1
            })
        })
        .collect()
}

fn without_blocks(text: &str) -> String {
    let map = line_map(text);
    text.split_inclusive('\n').enumerate().filter(|(n, _)| map[*n].is_some()).map(|(_, l)| l).collect()
}

/// 摘除我们加的一切，恢复被停用的行。用于文件后来又被用户改过时的撤销。
pub fn strip(text: &str) -> String {
    without_blocks(text)
        .split_inclusive('\n')
        .filter(|l| !l.trim_end().ends_with(ADD))
        .map(|l| {
            let indent = l.len() - l.trim_start().len();
            match l[indent..].strip_prefix(OFF) {
                Some(orig) => format!("{}{orig}", &l[..indent]),
                None => l.to_owned(),
            }
        })
        .collect()
}

pub fn attached(text: &str) -> bool {
    text.lines().any(|l| l.trim_start().starts_with(OPEN))
}

/// 启动脚本里还有哪些旧管理器在加载。
pub fn loaders(text: &str) -> Vec<&'static str> {
    let live = |l: &str| !l.trim_start().starts_with('#') && !l.trim_start().starts_with(": #");
    LOADERS
        .iter()
        .filter(|(_, sigs)| text.lines().any(|l| live(l) && sigs.iter().any(|s| l.contains(s))))
        .map(|(name, _)| *name)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rc(text: &str) -> Rc {
        let broken = !syntax_ok(ShellKind::Bash, text);
        Rc { path: "/x/.bashrc".into(), shell: ShellKind::Bash, text: Some(text.into()), top: has_guard(text), broken }
    }
    fn evidence() -> Evidence {
        Evidence {
            vars: [("HOME", "/nohome"), ("PATH", "/usr/bin")].map(|(k, v)| (k.to_owned(), v.to_owned())).into(),
            known: Table::new(),
            errors: vec!["bash: nosuchtool: command not found".into()],
        }
    }
    fn found(text: &str) -> Vec<(usize, Flaw)> {
        analyze(&rc(text), &evidence(), &[]).issues.into_iter().map(|i| (i.line + 1, i.flaw)).collect()
    }
    /// 改写后语法仍然正确，撤销后与原文一字不差，重复执行结果不变。
    fn check(text: &str, retire: &[String]) -> String {
        let r = rc(text);
        let a = analyze(&r, &evidence(), retire);
        let b = block("/c/env.sh", false);
        let after = edit(&r, &a.issues, &b);
        assert!(syntax_ok(ShellKind::Bash, &after), "改坏了语法：\n{after}");
        assert_eq!(strip(&after), text, "撤销后与原文不同");
        let again = rc(&after);
        let more = analyze(&again, &evidence(), retire);
        assert!(more.issues.is_empty(), "第二次仍报告问题：{:?}", more.issues);
        assert_eq!(edit(&again, &[], &b), after, "重复执行结果应不变");
        after
    }

    const MESSY: &str = r#"# ~/.bashrc
case $- in
    *i*) ;;
      *) return;;
esac
export PATH="/gone/a/bin:$PATH"
export PATH=/usr/local/bin:$PATH
export JAVA_HOME=/gone/jdk
export PATH="$JAVA_HOME/bin:$PATH"
. "$HOME/.missing/env"
eval "$(nosuchtool init -)"
if [ -d /gone/b ]; then
    export PATH="/gone/b:$PATH"
fi
export PYTHONHOME=/usr
cat <<'END' >/dev/null
export PATH="/gone/heredoc:$PATH"
END
export PATH=/usr/local/bin:$PATH
alias ll='ls -l'
"#;

    #[test]
    fn finds_dead_lines_and_leaves_guarded_or_quoted_text_alone() {
        use Flaw::*;
        assert_eq!(
            found(MESSY),
            [
                (6, DeadPath),
                (7, Duplicate),
                (8, DeadVar),
                (9, DeadPath),
                (10, DeadSource),
                (11, DeadEval),
                (15, Poison)
            ]
        );
        let after = check(MESSY, &[]);
        assert!(after.starts_with(OPEN), "有交互守卫时开头也要接入");
        assert!(after.trim_end().ends_with(CLOSE));
    }

    #[test]
    fn clobbered_path_is_rewritten_not_dropped() {
        let text = "export PATH=/usr/local/bin:~/bin\nls\n";
        assert_eq!(found(text), [(1, Flaw::Clobber)]);
        let after = check(text, &[]);
        assert!(after.contains("\nexport PATH=\"/usr/local/bin:$HOME/bin:$PATH\" # codamend-add\n"), "{after}");
        // 写全了系统目录的是有意重置。
        assert!(found("export PATH=/usr/local/bin:/usr/bin:/bin\n").is_empty());
    }

    #[test]
    fn variables_still_in_use_are_kept() {
        // 停用 JAVA_HOME 会让 if 里的 $JAVA_HOME/bin 塌成 /bin。
        let text = "export JAVA_HOME=/gone/jdk\nif true; then\n  PATH=$JAVA_HOME/bin:$PATH\nfi\n";
        assert!(found(text).is_empty());
    }

    #[test]
    fn duplicates_keep_the_line_that_decides_the_order() {
        let pre = "export PATH=/usr/bin:$PATH\nexport PATH=/usr/sbin:$PATH\nexport PATH=\"/usr/bin:$PATH\"\n";
        assert_eq!(found(pre), [(1, Flaw::Duplicate)]);
        let post = "PATH=$PATH:/usr/bin\nPATH=$PATH:/usr/sbin\nPATH=$PATH:/usr/bin\n";
        assert_eq!(found(post), [(3, Flaw::Duplicate)]);
    }

    #[test]
    fn unknown_or_complex_statements_are_never_judged() {
        for text in [
            "export PATH=\"$UNKNOWN/bin:$PATH\"\n",
            "export PATH=\"$(npm bin):$PATH\"\n",
            "export PATH=/gone:$PATH; echo hi\n",
            "[ -s /gone/nvm.sh ] && . /gone/nvm.sh\n",
            "export PATH='/gone:$PATH'\n",
            "export PATH=\"/gone${PATH:+:${PATH}}\"\n",
            "export PATH=/media/usb/bin:$PATH\n",
            "foo() {\n  export PATH=/gone:$PATH\n}\n",
            "function foo {\n  . /gone/x\n}\n",
            "export PATH=/gone:\\\n$PATH\n",
            "x='\nexport PATH=/gone:$PATH\n'\n",
            // 用户自己定义的函数，没有报错就不算失效。
            "eval \"$(my_function init)\"\n",
        ] {
            assert!(found(text).is_empty(), "不该动：{text}");
            check(text, &[]);
        }
    }

    #[test]
    fn broken_files_only_get_a_block_on_top() {
        let text = "alias a=b\nif [ -d /x ]; then\n";
        let r = rc(text);
        assert!(r.broken);
        let r = Rc { top: true, ..r };
        let a = analyze(&r, &evidence(), &[]);
        assert!(a.opaque && a.issues.is_empty());
        let after = edit(&r, &a.issues, &block("/c/env.sh", false));
        assert!(after.starts_with(OPEN) && after.matches(OPEN).count() == 1);
        assert_eq!(strip(&after), text);
    }

    #[test]
    fn retiring_managers_works_inside_conditionals() {
        let text = r#"export NVM_DIR="$HOME/.nvm"
[ -s "$NVM_DIR/nvm.sh" ] && \. "$NVM_DIR/nvm.sh"  # This loads nvm
[ -s "$NVM_DIR/bash_completion" ] && \. "$NVM_DIR/bash_completion"
FNM_PATH="/usr"
if [ -d "$FNM_PATH" ]; then
  eval "`fnm env`"
fi
"#;
        let after = check(text, &["all".into()]);
        assert_eq!(after.matches("codamend-off").count(), 4, "{after}");
        assert_eq!(loaders(text), ["nvm", "fnm"]);
        assert!(loaders(&after).is_empty());
    }

    #[test]
    fn file_without_trailing_newline_stays_valid() {
        let after = edit(&rc("alias a=b"), &[], &block("/c/env.sh", false));
        assert!(after.starts_with("alias a=b\n# >>>"));
        assert_eq!(strip(&after).trim_end(), "alias a=b");
    }
}
