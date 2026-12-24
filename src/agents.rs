//! 写给 AI 编程代理的规则：从源头上不再每个项目装一套工具链。

const OPEN: &str = "<!-- codamend:start -->";
const CLOSE: &str = "<!-- codamend:end -->";

pub fn rules() -> String {
    format!(
        "{OPEN}
## 本机工具链由 codamend 统一管理

- 直接使用 `node`、`npm`、`python3`、`pip`、`java`、`go`。它们会按项目里的版本文件自动选版本，没有声明就用全局默认。
- 不要安装 nvm、fnm、volta、pyenv、conda、SDKMAN，不要用 apt、brew、curl 另装运行时，也不要把运行时下载到项目目录。
- 看到“本机没有，先用 … 运行”的提醒时，在项目目录里运行 `codamend install` 补齐。
- 需要某个版本时运行 `codamend install node@20`，本机已有就不会重复下载。
- 固定项目版本用已有的标准文件：`.nvmrc`、`.python-version`、`.java-version`、`go.mod`，或运行 `codamend use node@20 --project`。
- Python 依赖装进项目的 `.venv`（`python3 -m venv .venv`），不要用 `sudo pip` 或 `--break-system-packages`。
- 不要改 `~/.bashrc`、`~/.zshrc`、`~/.profile` 里的 PATH 或 JAVA_HOME。环境有问题时运行 `codamend doctor --json`，按每条的 `fix` 处理。
{CLOSE}
"
    )
}

/// 把规则放进已有文件；之前写过就原地更新。
pub fn merge(text: &str) -> String {
    if let (Some(a), Some(b)) = (text.find(OPEN), text.find(CLOSE))
        && a < b
    {
        let end = b + CLOSE.len();
        return format!("{}{}{}", &text[..a], rules().trim_end(), &text[end..]);
    }
    let gap = if text.is_empty() || text.ends_with("\n\n") {
        ""
    } else if text.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    format!("{text}{gap}{}", rules())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merging_twice_changes_nothing_and_keeps_other_text() {
        let once = merge("# 我的规则\n");
        assert!(once.starts_with("# 我的规则\n\n<!--"));
        assert_eq!(merge(&once), once);
        let edited = once.replace("## 本机工具链", "## 旧标题") + "尾部\n";
        assert_eq!(merge(&edited), once + "尾部\n");
    }
}
