//! 全工程共用的数据模型。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{owner, sys, version::Version};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    Node,
    Python,
    Java,
    Go,
}

impl Runtime {
    pub const ALL: [Runtime; 4] = [Runtime::Node, Runtime::Python, Runtime::Java, Runtime::Go];

    pub fn id(self) -> &'static str {
        match self {
            Runtime::Node => "node",
            Runtime::Python => "python",
            Runtime::Java => "java",
            Runtime::Go => "go",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Runtime::Node => "Node.js",
            Runtime::Python => "Python",
            Runtime::Java => "Java",
            Runtime::Go => "Go",
        }
    }

    /// 代表这个运行时的主命令。
    pub fn command(self) -> &'static str {
        match self {
            Runtime::Python => "python3",
            other => other.id(),
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.to_ascii_lowercase().as_str() {
            "node" | "nodejs" | "node.js" => Runtime::Node,
            "python" | "python3" | "py" => Runtime::Python,
            "java" | "jdk" | "openjdk" => Runtime::Java,
            "go" | "golang" => Runtime::Go,
            _ => return None,
        })
    }
}

/// 谁装的，决定了我们能对它做什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OwnerKind {
    /// 由 codamend 下载
    Managed,
    /// 系统包管理器
    System,
    /// nvm、pyenv、conda 等版本管理器
    Manager,
    /// 手工解压、没有登记过的独立目录
    Standalone,
    /// 位于某个项目内部，项目一删就没了
    Project,
    /// 随 IDE 或应用附带
    Bundled,
    /// 临时目录、下载目录、缓存
    Temp,
    /// 本机其他用户的。root 能看到它们，但登记后等于以 root 身份运行别人随时能改的程序
    Other,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Owner {
    pub kind: OwnerKind,
    pub name: String,
    /// 由它的主人来卸载时该用的命令。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub remove: Option<String>,
}

impl Owner {
    /// 位置是否稳定到可以登记为长期来源。
    pub fn adoptable(&self) -> bool {
        matches!(self.kind, OwnerKind::Managed | OwnerKind::System | OwnerKind::Manager | OwnerKind::Standalone)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Health {
    Ok {
        /// 能用但有缺口，例如 Python 没编进 ssl。
        #[serde(skip_serializing_if = "Vec::is_empty", default)]
        notes: Vec<String>,
    },
    /// 位置不可信，只做静态识别，没有运行过。
    Unverified,
    Broken {
        reason: String,
    },
}

impl Health {
    pub fn usable(&self) -> bool {
        matches!(self, Health::Ok { .. })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Install {
    pub runtime: Runtime,
    pub version: Version,
    /// 真实可执行文件（已解开符号链接），同时是唯一标识。
    pub exe: PathBuf,
    pub root: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub arch: Option<String>,
    /// 发行方或特殊形态：Temurin、JRE、conda……
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub flavor: Option<String>,
    pub owner: Owner,
    pub health: Health,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub size: Option<u64>,
    /// 识别时可执行文件的修改时间，用来发现它后来被原地升级过。
    #[serde(default)]
    pub mtime: i64,
}

impl Install {
    pub fn bin(&self) -> &Path {
        self.exe.parent().unwrap_or(&self.root)
    }

    /// 这份安装里某条命令的位置。
    ///
    /// Fedora、openSUSE 把几个版本装在同一个目录里，用 `node-22`、`npm-22` 这样的后缀区分。
    pub fn tool(&self, cmd: &str) -> PathBuf {
        if cmd == self.runtime.id() {
            return self.exe.clone();
        }
        let name = self.exe.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let suffix = name.strip_prefix(self.runtime.id()).unwrap_or_default();
        let named = self.bin().join(format!("{cmd}{suffix}"));
        if !suffix.is_empty() && named.exists() { named } else { self.bin().join(cmd) }
    }

    /// 目录是否只属于这个运行时。`/usr`、`~` 这类公共位置不能整体搬动或统计体积。
    ///
    /// 有人会把单个程序放进 `~/bin`，那样推出来的目录就是整个家目录，所以还要看有没有运行时自己的文件。
    pub fn exclusive(&self) -> bool {
        const SHARED: [&str; 5] = ["/usr", "/usr/local", "/opt/homebrew", "/home/linuxbrew/.linuxbrew", "/opt"];
        let mark = match self.runtime {
            Runtime::Node => "include/node".to_owned(),
            Runtime::Python => format!("lib/python{}", self.version.line_text(Runtime::Python)),
            Runtime::Java => "release".to_owned(),
            Runtime::Go => "VERSION".to_owned(),
        };
        !SHARED.iter().any(|s| self.root == Path::new(s))
            && !self.root.ends_with(".local")
            && !sys::home_dir().is_some_and(|home| home.starts_with(&self.root))
            && self.root.join(mark).exists()
    }

    /// 同一条卸载命令也对得上的另一份安装，例如备份里的旧家目录。
    ///
    /// 这些命令只认版本号，照着运行删掉的可能是另一份。
    pub fn has_twin(&self, all: &[Install]) -> bool {
        let apart = |o: &Install| !o.root.starts_with(&self.root) && !self.root.starts_with(&o.root);
        self.owner.remove.is_some() && all.iter().any(|o| o.owner.remove == self.owner.remove && apart(o))
    }

    /// 让它的主人卸载它的命令，在哪都能照抄。可能删错的不给，见 `has_twin`。
    pub fn uninstaller(&self, all: &[Install]) -> Option<String> {
        let home = sys::real_path(&sys::home_dir()?);
        owner::uninstaller(self, &home).filter(|_| !self.has_twin(all))
    }

    /// 用来看出原地换过没有的时间。pnpm 放在全局的 `node` 是它自己的垫片，实际用哪个版本写在旁边。
    pub fn stamp(exe: &Path) -> Option<i64> {
        let own = sys::mtime(exe)?;
        let target = format!(".pnpm-shim-v1-{}-target", exe.file_name()?.to_str()?);
        Some(sys::mtime(&exe.with_file_name(target)).unwrap_or(own))
    }

    /// 登记的信息是否还对得上：文件没有消失，也没有被包管理器原地换掉。
    pub fn fresh(&self) -> bool {
        Self::stamp(&self.exe) == Some(self.mtime)
    }

    /// 可以登记并由垫片调用。
    pub fn eligible(&self) -> bool {
        self.owner.adoptable() && self.health.usable() && !(self.runtime == Runtime::Python && self.version.major() < 3)
    }

    /// 体检时发现的缺口，代号见 `scan::note_text`。
    pub fn lacks(&self, code: &str) -> bool {
        matches!(&self.health, Health::Ok { notes } if notes.iter().any(|n| n == code))
    }

    pub fn spec(&self) -> String {
        format!("{}@{}", self.runtime.id(), self.version)
    }

    /// 测试用：在 `root/bin` 里放一个空文件，当作一份能用的安装。
    #[cfg(test)]
    pub fn sample(rt: Runtime, version: &str, root: &std::path::Path) -> Self {
        let exe = root.join("bin").join(rt.command());
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(&exe, "").unwrap();
        Install {
            runtime: rt,
            version: Version::parse(rt, version).unwrap(),
            root: root.to_owned(),
            arch: None,
            flavor: None,
            owner: Owner { kind: OwnerKind::Manager, name: "nvm".into(), remove: None },
            health: Health::Ok { notes: Vec::new() },
            size: None,
            mtime: sys::mtime(&exe).unwrap(),
            exe,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn versions_sharing_one_directory_are_told_apart_by_suffix() {
        let bin = sys::temp_dir("suffix");
        ["node", "node-20", "node-22", "npm", "npm-20"].iter().for_each(|n| fs::write(bin.join(n), "").unwrap());
        let at = |name: &str| Install {
            runtime: Runtime::Node,
            version: Version { nums: vec![20], pre: None },
            exe: bin.join(name),
            root: "/usr".into(),
            arch: None,
            flavor: None,
            owner: Owner { kind: OwnerKind::System, name: String::new(), remove: None },
            health: Health::Unverified,
            size: None,
            mtime: 0,
        };
        assert_eq!(at("node-20").tool("node"), bin.join("node-20"));
        assert_eq!(at("node-20").tool("npm"), bin.join("npm-20"));
        assert_eq!(at("node-22").tool("npm"), bin.join("npm"), "没有带后缀的就用通用的那个");
        assert_eq!(at("node").tool("npm"), bin.join("npm"));
        fs::remove_dir_all(bin).unwrap();
    }
}
