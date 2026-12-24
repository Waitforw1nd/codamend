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
                .filter_map(|e| e.file_name().into_string().ok())
                .collect::<Vec<_>>()
        });
        let list = Rc::new(names.unwrap_or_default());
        self.dirs.insert(dir.to_owned(), list.clone());
        list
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

/// WSL 里挂载的 Windows 盘，如 `/mnt/c`。
pub fn on_windows(path: &Path) -> bool {
    let drive = path.strip_prefix("/mnt").ok().and_then(|p| p.iter().next());
    drive.is_some_and(|d| d.len() == 1) && std::env::var_os("WSL_DISTRO_NAME").is_some()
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
        for (d, f) in [("a", "x"), ("a", "y"), ("b", "x"), ("b", "z")] {
            fs::create_dir_all(dir.join(d)).unwrap();
            fs::write(dir.join(d).join(f), "#!/usr/bin/env -S node --x\n").unwrap();
            sys::make_executable(&dir.join(d).join(f)).unwrap();
        }
        fs::write(dir.join("a/readme"), "").unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        let mut l = Lister::default();
        let before = l.table(&[a.clone(), b.clone()]);
        assert_eq!(before["x"], a.join("x"));
        assert!(!before.contains_key("readme"));
        let after = l.table(std::slice::from_ref(&b));
        let d = diff(&before, &after, |p| p.to_owned());
        assert_eq!((d.lost, d.same, d.changed.len()), (vec!["y".to_owned()], 1, 1));
        assert_eq!(env_command(&a.join("x")).unwrap(), ["node", "--x"]);
        fs::remove_dir_all(dir).unwrap();
    }
}
