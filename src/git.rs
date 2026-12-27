//! 看一个目录是不是提交在仓库里的。
//!
//! 提交进去的是克隆时一起来的，不是用户在这台机器上装的、建的。直接读 git 的索引：机器上不一定有 git，
//! 而且在别人的仓库里运行 git，会照着那里的配置去运行别的程序。

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use crate::sys;

/// 仓库里提交过的，都是相对仓库根的位置。
#[derive(Default)]
struct Held {
    /// 里面有提交过的文件的目录。
    dirs: HashSet<Vec<u8>>,
    /// 提交过的链接、子模块，和虚拟环境自己的那几个文件。别的文件不记，大仓库里有几十万个。
    items: HashSet<Vec<u8>>,
}

/// 索引文件的修改时间和大小，变了就重新读。
type Stamp = Vec<Option<(SystemTime, u64)>>;

/// `path` 是不是跟着它所在的仓库来的：目录要看里面有没有提交过的东西；经过一个提交过的链接才到的也算。
/// 单个文件只认得 `is_telling` 里的那几种。
pub fn tracks(path: &Path) -> bool {
    let Some(repo) = path.ancestors().skip(1).find(|up| up.join(".git").exists()) else { return false };
    let place = path.strip_prefix(repo).unwrap_or(path).components().map(|part| part.as_os_str().to_str());
    // 索引里一律用正斜杠；Windows 文件系统大小写不敏感，统一折叠后再比对，防止改名成 `.VENV` 绕过。
    let Some(place) = place.collect::<Option<Vec<_>>>().map(|place| place.join("/")) else { return false };
    let folded = String::from_utf8(fold_case(place.as_bytes())).unwrap_or(place);
    let held = committed(repo);
    let mut ups = folded.match_indices('/').map(|(at, _)| &folded[..at]).chain([folded.as_str()]);
    held.dirs.contains(folded.as_bytes()) || ups.any(|up| held.items.contains(up.as_bytes()))
}

fn fold_case(bytes: &[u8]) -> Vec<u8> {
    #[cfg(unix)]
    {
        bytes.to_vec()
    }
    #[cfg(windows)]
    {
        if bytes.is_ascii() {
            bytes.to_ascii_lowercase()
        } else {
            std::str::from_utf8(bytes).map_or_else(|_| bytes.to_ascii_lowercase(), |s| s.to_lowercase().into_bytes())
        }
    }
}

/// 提交了它，就是把虚拟环境或可执行工具链提交进去了（普通源码文本不逐个记，避免几十万文件的大仓库占满内存）。
fn is_telling(name: &[u8]) -> bool {
    let file = name.rsplit(|b| *b == b'/').next().unwrap_or(name);
    let lower = file.to_ascii_lowercase();
    let f = lower.as_slice();
    if f == b"pyvenv.cfg" || f.starts_with(b"python") {
        return true;
    }
    if let Some(dot) = f.iter().rposition(|b| *b == b'.') {
        let ext = &f[dot + 1..];
        if matches!(ext, b"exe" | b"cmd" | b"bat" | b"com" | b"ps1" | b"dll" | b"sh" | b"py" | b"js" | b"cjs" | b"mjs")
        {
            return true;
        }
    }
    matches!(
        f,
        b"node"
            | b"npm"
            | b"npx"
            | b"corepack"
            | b"pnpm"
            | b"yarn"
            | b"bun"
            | b"uv"
            | b"pip"
            | b"pip3"
            | b"pipx"
            | b"poetry"
            | b"pipenv"
            | b"conda"
            | b"java"
            | b"javac"
            | b"mvn"
            | b"gradle"
            | b"go"
            | b"gofmt"
            | b"git"
            | b"gh"
            | b"pwsh"
            | b"bash"
            | b"zsh"
            | b"fish"
            | b"sh"
    )
}

/// 大仓库的索引有几十 MB，里面又可能有上百个虚拟环境，不能每问一次就读一遍。
fn committed(repo: &Path) -> Arc<Held> {
    static SEEN: Mutex<BTreeMap<PathBuf, (Stamp, Arc<Held>)>> = Mutex::new(BTreeMap::new());
    let files = indexes(repo);
    let stamp = |file: &PathBuf| fs::metadata(file).and_then(|m| Ok((m.modified()?, m.len()))).ok();
    let stamp: Stamp = files.iter().map(stamp).collect();
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, held)) = seen.get(repo)
        && *at == stamp
    {
        return held.clone();
    }
    // 对象的编号有两种长度，索引里没有写是哪一种，看得懂的就是。
    let mut held = Held::default();
    for index in files.iter().filter_map(|file| sys::read_file(file)) {
        let part = [20, 32].into_iter().find_map(|hash| held_in(&index, hash)).unwrap_or_default();
        held.dirs.extend(part.dirs);
        held.items.extend(part.items);
    }
    let held = Arc::new(held);
    seen.insert(repo.to_owned(), (stamp, held.clone()));
    held
}

/// 仓库的索引文件。用了 `core.splitIndex` 的，大部分在另一个文件里。
fn indexes(repo: &Path) -> Vec<PathBuf> {
    let entry = repo.join(".git");
    // 工作树和子模块的 `.git` 是个文件，写着真正的位置。
    let moved = sys::read_text(&entry);
    let moved = moved.and_then(|text| Some(repo.join(text.trim().strip_prefix("gitdir: ")?)));
    let files = fs::read_dir(moved.unwrap_or(entry)).into_iter().flatten().flatten();
    let index = |name: &str| name == "index" || name.starts_with("sharedindex.");
    let mut files: Vec<PathBuf> =
        files.filter(|e| e.file_name().to_str().is_some_and(index)).map(|e| e.path()).collect();
    files.sort();
    files
}

/// 索引里写着哪些；看不懂返回 None。
fn held_in(index: &[u8], hash: usize) -> Option<Held> {
    let word = |at: usize| Some(u32::from_be_bytes(index.get(at..at + 4)?.try_into().ok()?));
    let (version, count) = (word(4)?, word(8)?);
    if !index.starts_with(b"DIRC") || !(2..=4).contains(&version) {
        return None;
    }
    let Held { mut dirs, mut items } = Held::default();
    // 压缩包里的可以是特意做的，层数极多，几十 MB 就能占满内存。
    let mut room = 64_usize << 20;
    let mut name: Vec<u8> = Vec::new();
    let mut at = 12;
    for _ in 0..count {
        let start = at;
        let link = matches!(word(at + 24)? & 0o170000, 0o120000 | 0o160000);
        at += 40 + hash;
        let long = version > 2 && index.get(at)? & 0x40 != 0;
        let length = usize::from(u16::from_be_bytes([*index.get(at)?, *index.get(at + 1)?]) & 0xfff);
        at += if long { 4 } else { 2 };
        // 第四版只写和上一个不同的部分：先是上一个的末尾要去掉几个字节。
        let mut cut = name.len();
        if version == 4 {
            let mut byte = *index.get(at)?;
            cut = usize::from(byte & 0x7f);
            while byte & 0x80 != 0 {
                at += 1;
                byte = *index.get(at)?;
                cut = cut.checked_add(1)?.checked_mul(128)?.checked_add(usize::from(byte & 0x7f))?;
            }
            at += 1;
        }
        name.truncate(name.len().checked_sub(cut)?);
        let end = at + index.get(at..)?.iter().position(|b| *b == 0)?;
        name.extend_from_slice(&index[at..end]);
        if name.len().min(0xfff) != length {
            return None;
        }
        // 第四版前缀压缩按索引原始字节截断，`name` 必须保持原样；折叠后的 `key` 单独存入集合。
        let key = fold_case(&name);
        // 分成两个文件的，这里只写着哪一条变了，名字是空的。
        if (link || is_telling(&key)) && !key.is_empty() {
            room = room.checked_sub(key.len())?;
            items.insert(key.clone());
        }
        // 挨着的文件多半在同一个目录里，记过的不用再往上看。
        let mut dir = key.as_slice();
        while let Some(slash) = dir.iter().rposition(|b| *b == b'/') {
            dir = &dir[..slash];
            if dirs.contains(dir) {
                break;
            }
            room = room.checked_sub(dir.len())?;
            dirs.insert(dir.to_owned());
        }
        at = if version == 4 { end + 1 } else { start + (end - start) / 8 * 8 + 8 };
    }
    Some(Held { dirs, items })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn tells_committed_files_from_local_ones() {
        let repo = sys::real_path(&sys::temp_dir("git"));
        let git = |args: &[&str]| {
            let mut cmd = Command::new("git");
            let null_cfg = if cfg!(windows) { "NUL" } else { "/dev/null" };
            let cmd = cmd.current_dir(&repo).env("GIT_CONFIG_GLOBAL", null_cfg).args(args);
            cmd.output().is_ok_and(|out| out.status.success())
        };
        if !git(&["init", "-q"]) {
            return;
        }
        let put = |path: &str| {
            fs::create_dir_all(repo.join(path).parent().unwrap()).unwrap();
            fs::write(repo.join(path), "").unwrap();
        };
        let long = format!("{}/x", "很长的目录".repeat(16));
        ["a.txt", ".venv/pyvenv.cfg", ".venv/bin/python", "web/.venv/bin/python", "web/a", &long]
            .iter()
            .for_each(|path| put(path));
        #[cfg(unix)]
        std::os::unix::fs::symlink("/usr", repo.join("linked")).unwrap();
        let seen = |path: &str| tracks(&repo.join(path));
        assert!(!seen(".venv"), "还没有提交过");
        #[cfg(unix)]
        assert!(git(&["add", "-f", "a.txt", ".venv", "web/a", "linked", &long]));
        #[cfg(windows)]
        assert!(git(&["add", "-f", "a.txt", ".venv", "web/a", &long]));
        let check = |what: &str| {
            let deep = long.rsplit_once('/').unwrap().0;
            assert!(seen(".venv") && seen(".venv/bin") && seen("web") && seen(deep), "{what}");
            assert!(!seen("web/.venv") && !seen(".ven") && !seen(".venv/lib") && !seen("a.txt") && !seen(""), "{what}");
            // 经过提交的链接才到的地方也算；环境直接建在项目目录里时，要能单问这几个文件。
            #[cfg(unix)]
            assert!(seen("linked") && seen("linked/bin"), "{what}");
            assert!(seen(".venv/pyvenv.cfg") && seen(".venv/bin/python"), "{what}");
            assert!(!seen("pyvenv.cfg") && !seen("web/.venv/bin/python") && !seen("web/a"), "{what}");
        };
        check("第二版");
        for version in ["3", "4"] {
            assert!(git(&["update-index", "--index-version", version]));
            check(version);
        }
        assert!(git(&["update-index", "--split-index"]));
        check("分成两个文件");
        // 子模块、工作树的 `.git` 是个文件。
        fs::rename(repo.join(".git"), repo.join("real")).unwrap();
        fs::write(repo.join(".git"), "gitdir: real\n").unwrap();
        check("挪到别处");
        for (n, broken) in [&b""[..], b"DIRC", b"DIRC\0\0\0\x02\xff\xff\xff\xffxxxx"].iter().enumerate() {
            fs::remove_dir_all(repo.join("real")).unwrap();
            fs::create_dir_all(repo.join("real")).unwrap();
            fs::write(repo.join("real/index"), broken).unwrap();
            assert!(!seen(".venv"), "坏掉的索引 {n}");
        }
        // 每一条都比上一条深一层，写下来只要两个字节，展开之后占的地方是层数的平方。
        let chain = |deep: u32| {
            let length = |i: u32| (i * 2).min(0xfff) as u16;
            let entry = |i: u32| [&[0; 60][..], &length(i).to_be_bytes(), b"\0/a\0"].concat();
            let entries = (1..=deep).flat_map(entry).collect::<Vec<u8>>();
            held_in(&[&b"DIRC\0\0\0\x04"[..], &deep.to_be_bytes(), &entries].concat(), 20).map(|held| held.dirs.len())
        };
        assert_eq!((chain(1000), chain(9000)), (Some(1000), None));
        // 压缩包里也可以有管道，打开它会永远等下去。
        #[cfg(unix)]
        {
            fs::remove_file(repo.join("real/index")).unwrap();
            assert!(Command::new("mkfifo").arg(repo.join("real/index")).status().unwrap().success());
            assert!(!seen(".venv"));
        }
        fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn tracks_committed_executables_and_folds_case_on_windows() {
        let repo = sys::real_path(&sys::temp_dir("git-exe"));
        let git = |args: &[&str]| {
            let mut cmd = Command::new("git");
            let null_cfg = if cfg!(windows) { "NUL" } else { "/dev/null" };
            cmd.current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", null_cfg)
                .args(args)
                .output()
                .is_ok_and(|o| o.status.success())
        };
        if !git(&["init", "-q"]) {
            fs::remove_dir_all(repo).unwrap();
            return;
        }
        for rel in [
            "tools/pwsh.exe",
            "tools/pwsh.dll",
            "cmd/git.exe",
            "bin/node.exe",
            "Scripts/npm.cmd",
            ".venv/pyvenv.cfg",
            "docs/readme.txt",
        ] {
            let p = repo.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "stub").unwrap();
        }
        assert!(git(&["add", "-f", "."]));

        assert!(tracks(&repo.join("tools/pwsh.exe")));
        assert!(tracks(&repo.join("cmd/git.exe")));
        assert!(tracks(&repo.join("bin/node.exe")));
        assert!(tracks(&repo.join("Scripts/npm.cmd")));
        assert!(!tracks(&repo.join("docs/readme.txt")), "普通文本文件不逐条计入 items");
        assert!(!tracks(&repo.join("tools/untracked.exe")));

        #[cfg(windows)]
        {
            assert!(tracks(&repo.join(".VENV")), "NTFS 大小写变体 .VENV 必须同样命中 git::tracks");
            assert!(tracks(&repo.join(".VENV/PYVENV.CFG")));
            assert!(tracks(&repo.join("TOOLS/PWSH.EXE")));
            assert!(tracks(&repo.join("CMD/GIT.EXE")));
        }

        fs::remove_dir_all(repo).unwrap();
    }
}
