//! 分析并改写 shell 启动脚本。
//!
//! 启动脚本是代码，不是数据，所以守三条线：
//! 1. 只处理自成一句、处于顶层的简单语句；整个文件有一处看不懂，就一行都不改，只加接入块。
//! 2. 停用的行换成 `:` 空操作并保留原文，放在任何位置都不破坏语法，也随时能还原。
//! 3. 改完用对应 shell 的语法检查过一遍再落盘。

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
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

/// 某个 shell 会读的启动脚本，也就是需要接入的那些。
pub fn paths(shell: ShellKind, home: &Path, env: &BTreeMap<String, String>) -> Vec<PathBuf> {
    let base = |var: &str, or: PathBuf| env.get(var).filter(|v| !v.is_empty()).map_or(or, PathBuf::from);
    match shell {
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
        #[cfg(windows)]
        ShellKind::PowerShell => vec![
            home.join("Documents/WindowsPowerShell/Microsoft.PowerShell_profile.ps1"),
            home.join("Documents/WindowsPowerShell/profile.ps1"),
        ],
        #[cfg(windows)]
        ShellKind::Pwsh => vec![
            home.join("Documents/PowerShell/Microsoft.PowerShell_profile.ps1"),
            home.join("Documents/PowerShell/profile.ps1"),
        ],
        #[cfg(windows)]
        ShellKind::Cmd => Vec::new(),
        #[cfg(windows)]
        ShellKind::GitBash => vec![home.join(".bashrc"), home.join(".bash_profile"), home.join(".profile")],
    }
}

/// 某个 shell 的全部启动脚本，连同内容。
pub fn files(shell: ShellKind, home: &Path, env: &BTreeMap<String, String>) -> Vec<Rc> {
    paths(shell, home, env)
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
            // 非交互时提前 return 的守卫会让末尾的接入块失效，`ssh 主机 命令` 就是这种情况；
            // 还要在旧管理器加载之前，记下当前终端切换过什么，见 `shim::env_sh`。
            let interactive = [".bashrc", ".zshrc", "config.fish"].iter().any(|name| path.ends_with(name));
            let top = broken || interactive || !loaders(body).is_empty();
            Some(Rc { path, shell, text, top, broken })
        })
        .collect()
}

pub fn syntax_ok(shell: ShellKind, text: &str) -> bool {
    parse(shell, text).is_none_or(|o| o.ok)
}

/// 写到这里正好是完整的几句话，后面可以插东西。heredoc 还没结束时 shell 只告警，不算出错，所以要一声不吭才行。
fn complete(shell: ShellKind, text: &str) -> bool {
    parse(shell, text).is_some_and(|o| o.ok && o.stderr.trim().is_empty())
}

/// 让对应的 shell 只检查语法，不运行。检查不了就是 None。
///
/// 从别的机器登录时带来的语言设置，这里可能没有安装，bash 每次启动都会为它告警。检查语法用不着它。
fn parse(shell: ShellKind, text: &str) -> Option<sys::Captured> {
    let exe = shell.find()?;
    let dir = sys::temp_dir("syntax");
    let file = dir.join("rc");
    let out = fs::write(&file, text)
        .ok()
        .and_then(|()| sys::capture(Command::new(exe).arg("-n").arg(&file).env("LC_ALL", "C")).ok());
    let _ = fs::remove_dir_all(dir);
    out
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

/// 各条简单命令的词，不含前面的 `then`、变量赋值和末尾的注释。只求认得出常见的写法。
fn commands(text: &str) -> impl Iterator<Item = Vec<&str>> {
    let lines = text.lines().filter(|l| !l.trim_start().starts_with('#'));
    lines.flat_map(|l| l.split([';', '&', '|'])).filter_map(|part| {
        let words = part.split_whitespace().take_while(|w| !w.starts_with('#')).map(|w| w.trim_matches(['"', '\'']));
        let lead = |w: &&str| ["then", "else", "do", "if", "!", "{", "("].contains(w) || w.contains('=');
        let words: Vec<&str> = words.skip_while(lead).collect();
        (!words.is_empty()).then_some(words)
    })
}

/// 启动脚本换掉自己的那条语句。
pub struct Handover {
    /// 换成哪个；写成 `exec "$SHELL"` 的从文本里看不出来。
    pub shell: Option<ShellKind>,
    pub login: bool,
}

/// 找出换成另一个 shell 的语句：`exec zsh`、`[ -t 1 ] && exec /usr/bin/fish -l`、单独一行的 `zsh`。
pub fn handover(text: &str) -> Option<Handover> {
    commands(text).find_map(|words| {
        let exec = words[0] == "exec";
        let mut rest =
            words.iter().skip(usize::from(exec)).skip_while(|w| exec && (w.starts_with('-') || **w == "env"));
        let program = rest.next()?;
        let shell = ShellKind::of(Path::new(program));
        // 单独写 `bash` 的多半是在提问或举例，换成别的 shell 才有意义。
        let fits = match shell {
            Some(ShellKind::Sh) => false,
            Some(ShellKind::Bash) => exec,
            Some(_) => true,
            None => exec && program.starts_with('$') && program.to_uppercase().contains("SH"),
        };
        // 后面还有脚本或 `-c` 的是拿它跑一段东西，跑完就回来。
        let flags: Vec<&&str> = rest.collect();
        let only_flags = flags.iter().all(|w| **w != "-c" && w.starts_with(['-', '$']));
        let login = words[1..].iter().any(|w| ["-l", "--login"].contains(w));
        (fits && only_flags).then_some(Handover { shell, login })
    })
}

/// 启动脚本加载的其他文件。
pub fn sourced(text: &str, vars: &BTreeMap<String, String>) -> Vec<PathBuf> {
    let files = commands(text).filter(|words| words.len() > 1 && ["source", "."].contains(&words[0]));
    files.filter_map(|words| Some(PathBuf::from(expand(words[1], vars)?))).collect()
}

/// 文本里给各个变量写的值，不管那一句会不会执行。算不出来的跳过。
pub fn assigned(text: &str, vars: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let lines = text.lines().filter(|l| !l.trim_start().starts_with('#'));
    let parts = lines.flat_map(|l| l.split([';', '&', '|', '{', '(']));
    let pairs = parts.flat_map(|part| {
        let words: Vec<&str> = part.split_whitespace().take_while(|w| !w.starts_with('#')).collect();
        // fish 写成 `set -gx NAME 值`。
        let mut rest = words.iter().skip(1).skip_while(|w| w.starts_with('-'));
        let fish = (words.first() == Some(&"set")).then(|| Some((*rest.next()?, *rest.next()?))).flatten();
        words.into_iter().filter_map(|w| w.split_once('=')).chain(fish).collect::<Vec<_>>()
    });
    let value = |text: &str| expand(text.trim_matches(['"', '\'']), vars);
    pairs.filter_map(|(name, text)| Some((name.to_owned(), value(text)?))).collect()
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
    let map = line_map(text);
    for (n, line) in lines.iter().enumerate() {
        let t = line.trim();
        let idle = t.is_empty() || t.starts_with('#') || t.starts_with(": #");
        if map[n].is_none() || idle || t.ends_with(ADD.trim_start()) {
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

/// 接入块放在哪里。
#[derive(Clone, Copy, PartialEq)]
pub enum Spot {
    Top,
    /// 会让文件提前结束的语句之前，见 `exits`。
    Exit,
    End,
}

/// 接入块。用 `if` 而不是 `&&`：目录被手工删掉时不留下失败的退出码。
pub fn block(env_file: &str, fish: bool, spot: Spot) -> String {
    let load = if fish {
        let mark = if spot == Spot::Top { "set -g _codamend_top 1; " } else { "" };
        format!("if test -f \"{env_file}\"; {mark}source \"{env_file}\"; end")
    } else {
        let run = match spot {
            Spot::Top => format!("_codamend_top=1; . \"{env_file}\""),
            // 交互式的会接着往下走，由末尾那一块来做。
            Spot::Exit => format!("case $- in *i*) ;; *) . \"{env_file}\" ;; esac"),
            Spot::End => format!(". \"{env_file}\""),
        };
        format!("if [ -f \"{env_file}\" ]; then {run}; fi")
    };
    format!("{OPEN} 由 codamend 管理，撤销请运行 codamend undo\n{load}\n{CLOSE}\n")
}

/// 哪些语句会让文件提前结束，而它前面还没有接入块，或者从上一个接入块到这里又做过别的事。给出它们从第几个字节开始。
///
/// 非交互的 shell 读到 `[ -z "$PS1" ] && return` 这样的守卫就走了，轮不到末尾的接入块。有人特意把 nvm 和 PATH
/// 挪到守卫前面，好让 `ssh 主机 '命令'` 也用得上，它们又会排到开头的接入块前面去。
///
/// 从哪里到哪里是一句话，是我们自己看出来的，要再让 shell 确认一遍：插在一句话中间，后面的别名和变量会全部丢掉。
fn exits(shell: ShellKind, text: &str, top: bool) -> Vec<usize> {
    struct Sentence {
        at: usize,
        /// 函数里的 return 不会结束文件。
        function: bool,
        leaves: bool,
        off: bool,
        /// 要看上一句的退出码，中间不能插别的。
        status: bool,
    }
    let defines = |body: &str| {
        let name = body.split_once('(').filter(|(_, rest)| rest.trim_start().starts_with(')')).map(|(name, _)| name);
        body.starts_with("function ") || name.is_some_and(|n| !n.trim().contains([' ', '\t', '=']))
    };
    let leaves = |line: &str| {
        // case 的模式写在命令前面，如 `*) return`、`* ) return`。
        let mut first = commands(line).filter_map(|words| {
            let pattern = words.iter().position(|w| w.ends_with(')'));
            let pattern = pattern.filter(|at| !words[..*at].iter().any(|w| w.contains('(')));
            words.into_iter().nth(pattern.map_or(0, |at| at + 1))
        });
        first.any(|word| word == "return" || word == "exit")
    };
    let Some(marks) = layout(text) else { return Vec::new() };
    let mut found: Vec<Sentence> = Vec::new();
    let (mut at, mut open, mut joined) = (0, false, false);
    for (line, mark) in text.split_inclusive('\n').zip(marks) {
        let (start, body) = (at, line.trim());
        at += line.len();
        let outer = mark == Mark { depth: 0, inside: false };
        if outer && (body.is_empty() || body.starts_with('#')) {
            continue;
        }
        if outer && !open {
            let (function, off) = (defines(body), body.starts_with(OFF));
            found.push(Sentence { at: start, function, leaves: false, off, status: false });
        }
        if let Some(now) = found.last_mut() {
            now.status |= line.contains("$?");
            // 引号和 heredoc 里的只是文字，用反斜杠接上来的不是。
            now.leaves |= (joined || !mark.inside) && !now.function && leaves(line);
        }
        joined = body.ends_with('\\');
        // 以 `&&`、`|` 结尾的还没说完；函数名后面的大括号可以另起一行。从中间插进去就改了意思。
        let code = body.split(" #").next().unwrap_or_default().trim_end();
        let ends = |mark: &str| body.ends_with(mark) || code.ends_with(mark);
        open = ends("&&") || ends("|") || ends("()") || (code.starts_with("function ") && !code.contains('{'));
    }
    let mut out = Vec::new();
    let mut busy = !top;
    for s in found {
        let fits = s.leaves && busy && !s.status && complete(shell, &text[..s.at]);
        if fits {
            out.push(s.at);
        }
        busy = if s.leaves { busy && !fits } else { busy || !s.off };
    }
    out
}

/// 停用有问题的行并放入接入块。已有的接入块会先移除，重复执行结果不变。
pub fn edit(rc: &Rc, issues: &[Issue], env_file: &str) -> String {
    let block = |spot| block(env_file, rc.shell == ShellKind::Fish, spot);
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
    if rc.shell != ShellKind::Fish && !rc.broken {
        exits(rc.shell, &out, rc.top).into_iter().rev().for_each(|at| out.insert_str(at, &block(Spot::Exit)));
    }
    if rc.top {
        let at = if out.starts_with("#!") { out.find('\n').map_or(out.len(), |i| i + 1) } else { 0 };
        out.insert_str(at, &block(Spot::Top));
    }
    if !rc.broken {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&block(Spot::End));
    }
    out
}

/// 原文行号 → 去掉接入块之后的行号。
///
/// 只认首尾的标记，和加载 env 的那一句。有人手工删掉过其中一行时，两个标记之间还有用户的内容，不能跟着删。
fn line_map(text: &str) -> Vec<Option<usize>> {
    let (mut opened, mut next) = (false, 0);
    text.split('\n')
        .map(|l| {
            let l = l.trim_start();
            let named = |files: [&str; 2]| files.iter().any(|file| l.contains(file));
            let load = ["if [ -f \"", "if test -f \""].iter().any(|head| l.starts_with(head))
                && (opened && named(["/env.sh\"", "/env.fish\""])
                    || named(["/.codamend/env.sh\"", "/.codamend/env.fish\""]));
            let ours = l.starts_with(OPEN) || l.starts_with(CLOSE) || load;
            opened = l.starts_with(OPEN);
            (!ours).then(|| {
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

/// 被我们停用的行，还原成原来的样子。
fn reopen(line: &str) -> Option<String> {
    let indent = line.len() - line.trim_start().len();
    line[indent..].strip_prefix(OFF).map(|orig| format!("{}{orig}", &line[..indent]))
}

fn is_added(line: &str) -> bool {
    line.trim_end().ends_with(ADD)
}

/// 摘除我们加的一切，恢复被停用的行。
pub fn strip(text: &str) -> String {
    let rest = without_blocks(text);
    let lines = rest.split_inclusive('\n').filter(|l| !is_added(l));
    lines.map(|l| reopen(l).unwrap_or_else(|| l.to_owned())).collect()
}

/// 撤销一次改动，同时留住用户后来改的内容。`before`、`after` 是那次改动前后的原文，`now` 是现在的。
///
/// 那次之前就已经接入的，接入要留着，只退回那一次停用和添加的行。
pub fn take_back(before: Option<&str>, after: &str, now: &str) -> String {
    let Some(before) = before.filter(|b| attached(b)) else { return strip(now) };
    let ours = |text: &str| -> BTreeSet<String> {
        text.lines().filter(|l| reopen(l).is_some() || is_added(l)).map(|l| l.trim_end().to_owned()).collect()
    };
    let (old, new) = (ours(before), ours(after));
    let fresh = |l: &str| new.contains(l.trim_end()) && !old.contains(l.trim_end());
    now.split_inclusive('\n').filter_map(|l| if fresh(l) { reopen(l) } else { Some(l.to_owned()) }).collect()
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

    #[test]
    fn recognizes_startup_files_that_hand_over_to_another_shell() {
        use ShellKind::*;
        let cases = [
            ("exec zsh", Some((Some(Zsh), false))),
            ("exec -l /usr/bin/zsh", Some((Some(Zsh), true))),
            ("[ -t 1 ] && exec zsh -l  # 换成 zsh", Some((Some(Zsh), true))),
            ("[[ $- == *i* ]] && exec env fish", Some((Some(Fish), false))),
            ("if [ -t 1 ]; then\n  exec fish $LOGIN_OPTION\nfi", Some((Some(Fish), false))),
            ("export SHELL=/bin/zsh; exec \"/bin/zsh\"", Some((Some(Zsh), false))),
            ("export X=1\nzsh", Some((Some(Zsh), false))),
            ("[ -z \"$ZSH_VERSION\" ] && exec \"$SHELL\" -l", Some((None, true))),
            ("# exec zsh\necho exec zsh\nalias z='exec zsh'\nplugins=(git zsh)", None),
            ("case $SHELL in\n  zsh) x ;;\nesac\ncommand -v zsh\n[ -x /bin/zsh ]", None),
            ("exec tmux new zsh\nzsh -c 'echo x'\nexec bash ~/run.sh\nexec 2>/dev/null\nexec $TERMINAL", None),
        ];
        for (text, want) in cases {
            assert_eq!(handover(text).map(|h| (h.shell, h.login)), want, "{text}");
        }
        let vars = BTreeMap::from([("HOME".to_owned(), "/h".to_owned())]);
        let text = "[ -f ~/.a ] && . ~/.a\nif true; then source \"$HOME/.b\"; fi\n. $UNKNOWN/c";
        assert_eq!(sourced(text, &vars), [PathBuf::from("/h/.a"), PathBuf::from("/h/.b")]);
    }

    #[test]
    fn finds_what_startup_files_assign_even_if_it_never_runs() {
        let vars = BTreeMap::from([("HOME".to_owned(), "/h".to_owned())]);
        let text = "export NVM_DIR=\"$HOME/tools/nvm\"  # nvm
# export A=/no
nvm() { unset -f nvm; export B=/data/nvm; . \"$B/nvm.sh\"; nvm \"$@\"; }
[ -z \"$C\" ] && C='~/c' . ~/x
set -gx D /fish/d
set -x E ~/e; set F
G=$(brew --prefix nvm) H=\"$UNKNOWN/h\"
GOPATH=/go";
        let found = assigned(text, &vars);
        let found: Vec<(&str, &str)> = found.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect();
        let want = [
            ("NVM_DIR", "/h/tools/nvm"),
            ("B", "/data/nvm"),
            ("C", "/h/c"),
            ("D", "/fish/d"),
            ("E", "/h/e"),
            ("GOPATH", "/go"),
        ];
        assert_eq!(found, want);
    }

    #[test]
    fn taking_back_one_change_keeps_earlier_ones_and_later_edits() {
        let block = block("$HOME/.codamend/env.sh", false, Spot::End);
        // 第一次救援停用了 a、接入；第二次停用了 b，又加了一行；之后用户自己加了 c。
        let first = format!("{OFF}a\nb\n{block}");
        let second = format!("{OFF}a\n  {OFF}b\nnew{ADD}\n{block}");
        let now = second.clone() + "c\n";
        assert_eq!(take_back(Some(&first), &second, &now), format!("{OFF}a\n  b\n{block}c\n"));
        assert_eq!(take_back(Some("a\nb\n"), &first, &(first.clone() + "c\n")), "a\nb\nc\n");
        assert_eq!(take_back(None, &block, &(block.clone() + "c\n")), "c\n");
        // 已经摘干净的，再退一次不会变。
        assert_eq!(take_back(Some("a\nb\n"), &first, "a\nb\nc\n"), "a\nb\nc\n");
    }

    // 以下用例依赖 Unix 宿主机的 /usr/bin 目录与 bash -n 语法检查。
    #[cfg(unix)]
    mod unix {
        use super::*;

        fn rc(text: &str) -> Rc {
            let broken = !syntax_ok(ShellKind::Bash, text);
            Rc { path: "/x/.bashrc".into(), shell: ShellKind::Bash, text: Some(text.into()), top: true, broken }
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
            let after = edit(&r, &a.issues, "/c/env.sh");
            assert!(syntax_ok(ShellKind::Bash, &after), "改坏了语法：\n{after}");
            assert_eq!(strip(&after), text, "撤销后与原文不同");
            let again = rc(&after);
            let more = analyze(&again, &evidence(), retire);
            assert!(more.issues.is_empty(), "第二次仍报告问题：{:?}", more.issues);
            assert_eq!(edit(&again, &[], "/c/env.sh"), after, "重复执行结果应不变");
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
            assert!(after.starts_with(OPEN), "有交互守卫，开头也要接入");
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
        fn a_damaged_block_never_takes_user_lines_with_it() {
            let text = "x=1\n[ -z \"$PS1\" ] && return\nalias ll='ls -l'\nexport TOKEN=abc\n";
            let attach = |text: &str| edit(&rc(text), &[], "$HOME/.codamend/env.sh");
            let whole = attach(text);
            let lines: Vec<&str> = whole.split_inclusive('\n').collect();
            let ours: Vec<usize> = (0..lines.len()).filter(|n| lines[*n].contains("codamend")).collect();
            assert_eq!(ours.len(), 9, "{whole}");
            // 接入块里随便哪一行被手工删掉了。
            for gone in ours {
                let rest: String = [&lines[..gone], &lines[gone + 1..]].concat().concat();
                assert_eq!(strip(&rest), text, "删掉的是第 {} 行", gone + 1);
                assert_eq!(attach(&rest), whole, "删掉的是第 {} 行", gone + 1);
            }
            // 别的工具也有自己的 env.sh。
            let other = "if [ -f \"$HOME/.deno/env.sh\" ]; then . \"$HOME/.deno/env.sh\"; fi\n";
            assert_eq!(strip(&attach(other)), other);
        }

        #[test]
        fn broken_files_only_get_a_block_on_top() {
            let text = "alias a=b\nif [ -d /x ]; then\n";
            let r = rc(text);
            assert!(r.broken);
            let a = analyze(&r, &evidence(), &[]);
            assert!(a.opaque && a.issues.is_empty());
            let after = edit(&r, &a.issues, "/c/env.sh");
            assert!(after.starts_with(OPEN) && after.matches(OPEN).count() == 1);
            assert_eq!(strip(&after), text);
        }

        #[test]
        fn early_exits_get_a_block_unless_nothing_ran_before_them() {
            let cases: [(&str, &[&str]); 18] = [
                // 发行版自带的守卫就是第一句，开头那一块已经够了。
                ("# 说明\ncase $- in\n  *i*) ;;\n    *) return;;\nesac\nPATH=/usr:$PATH\n", &[]),
                ("PATH=/usr:$PATH\n# 守卫\n[ -z \"$PS1\" ] && return\nx=1\n", &["[ -z"]),
                ("PATH=/usr:$PATH\ncase $- in *i*) ;; *) return ;; esac\n", &["case"]),
                ("x=1\nif [[ $- != *i* ]]; then\n  return\nfi\ny=1\n[ -n \"$Q\" ] || { exit; }\n", &["if [[", "[ -n"]),
                // 两道守卫之间什么都没做。
                ("x=1\n[ -z \"$PS1\" ] && return\n\n[ $TERM = dumb ] && return\n", &["[ -z"]),
                // 没写完的语句，要从它的开头算。
                ("x=1\ntrue &&\n\n  return\n", &["true"]),
                ("x=1\ntrue || # 说明\n  return\n", &["true"]),
                ("x=1\n[ -z \"$PS1\" ] \\\n  && return\n", &["[ -z"]),
                // 函数里的不算，大括号另起一行的也一样。
                ("x=1\nf() {\n  return 1\n}\ng()\n{\n  return\n}\nfunction h\n{\n  return\n}\nk () { exit; }\n", &[]),
                // 引号和 heredoc 里的只是文字。
                ("x=1\ncat <<E >/dev/null\nreturn\nE\ny='\nreturn\n'\nalias q='exit'\necho exit\n", &[]),
                // 停用了的行等于没有。
                ("export PATH=/gone:$PATH\n[ -z \"$PS1\" ] && return\n", &[]),
                ("a=(1 2)\n[ -z \"$PS1\" ] && return\n", &["[ -z"]),
                ("x=1\ncase $- in\n  *i* ) ;;\n  * ) return ;;\nesac\n", &["case"]),
                // 看着像另起一句，其实上一句还没完。插不进去的那句之后，真正的守卫照样要补。
                ("x=1\nup()\t# 说明\n{\n  [ -n \"$1\" ] || return\n}\n[ -z \"$PS1\" ] && return\n", &["[ -z"]),
                ("x=1\nup ( )\n{\n  [ -n \"$1\" ] || return\n}\n", &[]),
                ("x=1\n[ -z \"$PS1\" ] &&\t# 说明\n  return\n", &[]),
                ("m=$(cat <<E\na) b\nreturn\nE\n)\n", &[]),
                // 看的是上一句的退出码，中间不能插别的。
                ("x=1\n[[ $- == *i* ]]\nif [ $? -ne 0 ]; then return; fi\n", &[]),
            ];
            for (text, want) in cases {
                let after = check(text, &[]);
                let lines: Vec<&str> = after.lines().collect();
                let spots: Vec<usize> =
                    (0..lines.len()).filter(|n| lines[*n].contains("case $- in *i*) ;; *) . ")).collect();
                let next: Vec<&str> = spots.iter().map(|n| lines[n + 2]).collect();
                assert_eq!(next.len(), want.len(), "{after}");
                assert!(next.iter().zip(want).all(|(line, start)| line.starts_with(start)), "{after}");
            }
            // 没有开头那一块的文件，守卫就算是第一句也要补上。
            let profile = Rc { top: false, ..rc("[ -z \"$PS1\" ] && return\nx=1\n") };
            assert_eq!(edit(&profile, &[], "/c/env.sh").matches(OPEN).count(), 2);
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
            let after = edit(&rc("alias a=b"), &[], "/c/env.sh");
            assert!(after.contains("\nalias a=b\n# >>>"));
            assert_eq!(strip(&after).trim_end(), "alias a=b");
        }
    }
}
