//! 命令解析表：给定 PATH，每个命令名最终落到哪个文件。
//!
//! 救援前后各算一张表逐条对比，这是“没有误伤”的依据：
//! 除了声明要接管的命令，其余必须一条不少、一条不变。

use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
};

use crate::sys;

pub type Table = BTreeMap<String, PathBuf>;

/// 目录内容缓存；不同场景的 PATH 大多重叠，不必反复读盘。
#[derive(Default)]
pub struct Lister {
    dirs: HashMap<PathBuf, Rc<Vec<String>>>,
}

impl Lister {
    fn commands(&mut self, dir: &Path) -> Rc<Vec<String>> {
        if let Some(list) = self.dirs.get(dir) {
            return list.clone();
        }
        // WSL 把 Windows 的 PATH 也带了进来，跨系统逐个查属性要好几秒，而那边的文件一律显示为可执行。
        let foreign = on_windows(dir);
        let names = fs::read_dir(dir).map(|d| {
            d.flatten()
                .filter(|e| foreign || sys::is_executable(&e.path()))
                .filter_map(|e| e.file_name().into_string().ok().filter(|name| !passing(name)))
                .collect::<Vec<_>>()
        });
        let list = Rc::new(names.unwrap_or_default());
        self.dirs.insert(dir.to_owned(), list.clone());
        list
    }

    /// 这个目录里只有 `usable` 认可的命令是真的能用的。
    pub fn only(&mut self, dir: &Path, usable: impl Fn(&str) -> bool) {
        let names = self.commands(dir).iter().filter(|name| usable(name)).cloned().collect();
        self.dirs.insert(dir.to_owned(), Rc::new(names));
    }

    pub fn table(&mut self, path: &[PathBuf]) -> Table {
        let mut table = Table::new();
        for dir in path.iter().filter(|d| d.is_absolute()) {
            for name in self.commands(dir).iter() {
                table.entry(name.clone()).or_insert_with(|| dir.join(name));
            }
        }
        table
    }
}

/// 包管理器正在更新时的临时文件，一会儿就没了，不能当成丢了命令。系统自动更新随时可能在后台跑。
///
/// pyenv、npm 和 Alpine 的 apk 用点开头，dpkg 用 `foo.dpkg-new`，rpm 用 `foo;6a1b2c3d`。
fn passing(name: &str) -> bool {
    let rpm = |(_, id): (&str, &str)| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit());
    name.starts_with('.')
        || [".dpkg-new", ".dpkg-tmp"].iter().any(|end| name.ends_with(end))
        || name.rsplit_once(';').is_some_and(rpm)
}

/// WSL 里挂载的 Windows 盘，如 `/mnt/c`。
pub fn on_windows(path: &Path) -> bool {
    let drive = path.strip_prefix("/mnt").ok().and_then(|p| p.iter().next());
    drive.is_some_and(|d| d.len() == 1) && sys::in_wsl()
}

#[derive(Default)]
pub struct Diff {
    pub lost: Vec<String>,
    /// (命令, 原来, 现在)
    pub changed: Vec<(String, PathBuf, PathBuf)>,
    pub gained: Vec<String>,
    pub same: usize,
}

/// `real` 把路径换算成最终运行的文件，同一个文件换了入口不算变化。
pub fn diff(before: &Table, after: &Table, real: impl Fn(&Path) -> PathBuf) -> Diff {
    let mut d = Diff::default();
    for (name, old) in before {
        match after.get(name) {
            None => d.lost.push(name.clone()),
            Some(new) if new == old || real(new) == real(old) => d.same += 1,
            Some(new) => d.changed.push((name.clone(), old.clone(), new.clone())),
        }
    }
    d.gained = after.keys().filter(|k| !before.contains_key(*k)).cloned().collect();
    d
}

/// 脚本首行声明的解释器，返回 (解释器, 参数)。
pub fn shebang(path: &Path) -> Option<(PathBuf, Option<String>)> {
    let mut head = [0u8; 512];
    let n = std::io::Read::read(&mut fs::File::open(path).ok()?, &mut head).ok()?;
    let line = head[..n].strip_prefix(b"#!")?.split(|b| *b == b'\n').next()?;
    let line = String::from_utf8_lossy(line);
    let mut words = line.trim().splitn(2, char::is_whitespace);
    Some((words.next()?.into(), words.next().map(|a| a.trim().to_owned())))
}

/// `#!/usr/bin/env -S node --flag` 这类间接写法真正要执行的命令和参数。
pub fn env_command(path: &Path) -> Option<Vec<String>> {
    let (exe, arg) = shebang(path)?;
    (exe.file_name() == Some(OsStr::new("env"))).then_some(())?;
    let words = arg?;
    let words = words.split_whitespace().skip_while(|w| w.starts_with('-') || w.contains('='));
    let words: Vec<String> = words.map(str::to_owned).collect();
    (!words.is_empty()).then_some(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_match_wins_and_diff_reports_every_change() {
        let dir = sys::temp_dir("table");
        // 后面几个是 pyenv、apt、dnf 正在更新时的临时文件。
        let passing = [("a", ".pyenv-shim"), ("a", "bison.dpkg-new"), ("b", "bison;6a1b2c3d")];
        for (d, f) in [("a", "x"), ("a", "y"), ("b", "x"), ("b", "z")].into_iter().chain(passing) {
            fs::create_dir_all(dir.join(d)).unwrap();
            fs::write(dir.join(d).join(f), "#!/usr/bin/env -S node --x\n").unwrap();
            sys::make_executable(&dir.join(d).join(f)).unwrap();
        }
        fs::write(dir.join("a/readme"), "").unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        let mut l = Lister::default();
        let before = l.table(&[a.clone(), b.clone()]);
        assert_eq!(before["x"], a.join("x"));
        assert_eq!(before.keys().collect::<Vec<_>>(), ["x", "y", "z"]);
        let after = l.table(std::slice::from_ref(&b));
        let d = diff(&before, &after, |p| p.to_owned());
        assert_eq!((d.lost, d.same, d.changed.len()), (vec!["y".to_owned()], 1, 1));
        assert_eq!(env_command(&a.join("x")).unwrap(), ["node", "--x"]);
        fs::remove_dir_all(dir).unwrap();
    }
}
