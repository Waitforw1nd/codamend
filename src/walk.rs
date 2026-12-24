//! 并行目录遍历。只读目录项，不跟随符号链接，不打开文件内容。

use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Condvar, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::sys;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    Link,
}

pub struct Entry {
    pub name: OsString,
    pub kind: Kind,
}

#[derive(Default)]
pub struct Stats {
    pub dirs: u64,
    /// 没有权限进入的目录数。
    pub denied: u64,
}

struct Queue {
    /// 待处理目录（附剩余深度）与正在处理的线程数。
    state: Mutex<(Vec<(PathBuf, u16)>, usize)>,
    wake: Condvar,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, (Vec<(PathBuf, u16)>, usize)> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// `visit` 收到每个目录的条目并返回是否继续深入；`skip` 按名字剪掉子目录。
pub fn walk<V, S>(roots: Vec<(PathBuf, u16)>, visit: V, skip: S) -> Stats
where
    V: Fn(&Path, &[Entry]) -> bool + Sync,
    S: Fn(&Path, &OsStr) -> bool + Sync,
{
    let queue = Queue { state: Mutex::new((roots, 0)), wake: Condvar::new() };
    let (dirs, denied) = (AtomicU64::new(0), AtomicU64::new(0));
    // 冷缓存时瓶颈在磁盘等待，线程数取核数的两倍更快。
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get() * 2).clamp(4, 16);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let mut entries = Vec::new();
                loop {
                    let batch = {
                        let mut q = queue.lock();
                        while q.0.is_empty() && q.1 > 0 {
                            q = queue.wake.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                        if q.0.is_empty() {
                            queue.wake.notify_all();
                            return;
                        }
                        q.1 += 1;
                        let take = (q.0.len() / threads).clamp(1, 32);
                        let at = q.0.len() - take;
                        q.0.split_off(at)
                    };
                    let mut found = Vec::new();
                    for (dir, depth) in batch {
                        dirs.fetch_add(1, Ordering::Relaxed);
                        entries.clear();
                        match fs::read_dir(&dir) {
                            Ok(list) => entries.extend(list.flatten().filter_map(|e| {
                                let t = e.file_type().ok()?;
                                let kind = if t.is_dir() {
                                    Kind::Dir
                                } else if t.is_symlink() {
                                    Kind::Link
                                } else if t.is_file() {
                                    Kind::File
                                } else {
                                    return None;
                                };
                                Some(Entry { name: e.file_name(), kind })
                            })),
                            Err(e) => {
                                if e.kind() == io::ErrorKind::PermissionDenied {
                                    denied.fetch_add(1, Ordering::Relaxed);
                                }
                                continue;
                            }
                        }
                        if visit(&dir, &entries) && depth > 0 {
                            let subdirs = entries.iter().filter(|e| e.kind == Kind::Dir && !skip(&dir, &e.name));
                            found.extend(subdirs.map(|e| (dir.join(&e.name), depth - 1)));
                        }
                    }
                    let mut q = queue.lock();
                    q.0.append(&mut found);
                    q.1 -= 1;
                    queue.wake.notify_all();
                }
            });
        }
    });
    Stats { dirs: dirs.into_inner(), denied: denied.into_inner() }
}

/// 目录实际占用的磁盘空间。
pub fn size(root: &Path) -> u64 {
    let total = AtomicU64::new(0);
    let seen = Mutex::new(HashSet::new());
    walk(
        vec![(root.to_owned(), u16::MAX)],
        |dir, entries| {
            let mut sum = 0;
            for e in entries.iter().filter(|e| e.kind == Kind::File) {
                if let Ok(meta) = fs::symlink_metadata(dir.join(&e.name)) {
                    let (bytes, shared) = sys::disk_usage(&meta);
                    let first = shared.is_none_or(|id| seen.lock().unwrap_or_else(|e| e.into_inner()).insert(id));
                    sum += if first { bytes } else { 0 };
                }
            }
            total.fetch_add(sum, Ordering::Relaxed);
            true
        },
        |_, _| false,
    );
    total.into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visits_everything_once_and_honours_limits() {
        let dir = sys::temp_dir("walk");
        for i in 0..40 {
            fs::create_dir_all(dir.join(format!("a{i}/b/c"))).unwrap();
            fs::create_dir_all(dir.join(format!("a{i}/skipme/deep"))).unwrap();
        }
        std::os::unix::fs::symlink(&dir, dir.join("loop")).unwrap();
        let skip = |_: &Path, n: &OsStr| n == "skipme";
        assert_eq!(walk(vec![(dir.clone(), u16::MAX)], |_, _| true, skip).dirs, 1 + 40 * 3);
        assert_eq!(walk(vec![(dir.clone(), 1)], |_, _| true, skip).dirs, 1 + 40);
        fs::write(dir.join("f1"), vec![1u8; 100_000]).unwrap();
        fs::hard_link(dir.join("f1"), dir.join("a0/f2")).unwrap();
        let bytes = size(&dir);
        assert!((100_000..150_000).contains(&bytes), "硬链接只应计一次，实际 {bytes}");
        fs::remove_dir_all(dir).unwrap();
    }
}
