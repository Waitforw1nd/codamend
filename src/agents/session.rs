//! 新会话直接读当前项目。只返回上下文，不启动项目程序，也不写规则、缓存或信任记录。
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use serde_json::{Value, json};

use super::{discovery, is_on, render, scope};
use crate::{overview::Overview, scan, state::Ctx, sys};

// 按完整行截短。宁可漏列包，也不把截断的路径当成命令。
const LIMIT: usize = 2400;

/// 只打印供用户审阅的配置。用本程序的绝对路径，避免从项目目录里找到同名程序。
pub fn codex_hook(exe: &Path) -> Result<Value> {
    #[cfg(windows)]
    let exe = &sys::strip_verbatim(exe.to_owned());
    ensure!(exe.is_absolute() && scan::readable(exe) && render::clean(exe), "程序路径不适合写入启动命令");
    #[cfg(windows)]
    let cmd = {
        ensure!(sys::is_local_drive_path(exe), "请用本地磁盘上的程序生成配置");
        crate::ui::cmd_path(exe, Path::new("")).replace('\\', "/")
    };
    #[cfg(unix)]
    let cmd = sys::quote(exe);
    Ok(json!({"hooks":{"SessionStart":[{
        "matcher":"^(startup|clear)$",
        "hooks":[{"type":"command","command":format!("{cmd} agents --session"),"timeout":5}]
    }]}}))
}

pub fn session(ctx: &Ctx) -> Result<String> {
    let home = sys::env("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| ctx.home.join(".codex"));
    context(ctx, &home, &std::env::current_dir()?)
}

fn context(ctx: &Ctx, codex: &Path, cwd: &Path) -> Result<String> {
    #[cfg(windows)]
    ensure!(sys::is_local_drive_path(codex), "Codex 目录不在本地");
    // 有效规则已经带了查询入口时保留原来的工作方式，不能在每个对话里收两次开销。
    if is_on(&discovery::codex_file(codex.join("AGENTS.md"))) {
        return Ok(String::new());
    }
    let last = ctx.inventory();
    let (dirs, more) = scope::roots(&ctx.home, &[cwd.to_owned()], &last.projects)?;
    let o = Overview::cached(ctx);
    let me = render::program(ctx, &o);
    let mut out = format!(
        "codamend 已查当前目录。优先复用，未列出或安装前全局查 `{me} have <包名或命令>`。换项目再用同一程序 agents --project .。\n\
        依赖按项目声明和锁文件隔离，其他环境只跑一次性脚本。未验证先问用户。勿擅自登记、下载运行时、卸载、清缓存或改默认版本、PATH、JAVA_HOME、启动脚本。\n"
    );
    #[cfg(windows)]
    out.push_str(
        "勿改注册表。按所列路径调用，使用 python，避开 pip.cmd。PowerShell 引号路径前加 &，Git Bash 去掉 &。\n",
    );
    #[cfg(unix)]
    out.push_str("禁止 sudo pip、--break-system-packages。救援先展示方案，用户同意后才应用。\n");
    if last.by.is_empty() || last.at.is_empty() {
        out.push_str("盘点不完整，缺失信息先核实。\n");
    }
    render::notices(&o, &me, &mut |s| out += &format!("- {s}\n"));
    if !dirs.is_empty() {
        out += &scope::details(ctx, &o, &last, &dirs, more);
    }
    Ok(limit(out))
}

fn limit(mut text: String) -> String {
    if text.len() > LIMIT {
        let tail = "其余请用 have 查询。\n";
        let end =
            text.match_indices('\n').map(|(i, _)| i + 1).take_while(|i| *i <= LIMIT - tail.len()).last().unwrap_or(0);
        text.truncate(end);
        text += tail;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn hook_is_anchored_and_does_not_expand_user_paths() {
        let dir = sys::temp_dir("codex-hook");
        let exe = dir.join("工具 目录").join("codamend.exe");
        let cfg = codex_hook(&exe).unwrap();
        let start = &cfg["hooks"]["SessionStart"][0];
        assert_eq!(start["matcher"], "^(startup|clear)$");
        let cmd = start["hooks"][0]["command"].as_str().unwrap();
        assert!(cmd.contains("工具 目录") && cmd.ends_with(" agents --session"));
        assert!(!cmd.contains('~'));
        assert!(codex_hook(Path::new("codamend")).is_err());
        assert!(codex_hook(&dir.join("@~evil")).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn startup_uses_only_the_current_project_and_never_rewrites_rules() {
        let dir = sys::temp_dir("session");
        let ctx = Ctx::at(&dir);
        let rules = dir.join(".codex");
        let work = dir.join("web");
        fs::create_dir_all(work.join("node_modules/library")).unwrap();
        fs::create_dir_all(&rules).unwrap();
        fs::write(work.join("package.json"), r#"{"dependencies":{"library":"1","@~/evil":"1"}}"#).unwrap();
        let pkg = work.join("node_modules/library/package.json");
        fs::write(&pkg, r#"{"version":"1.2.3"}"#).unwrap();
        let read = || context(&ctx, &rules, &work).unwrap();
        let first = read();
        assert!(first.contains("library") && first.contains("1.2.3") && first.contains(" have <"));
        assert!(!first.contains("evil") && !first.contains("进入或切换项目先查"));
        fs::write(&pkg, r#"{"version":"1.2.4"}"#).unwrap();
        assert!(read().contains("1.2.4"));
        assert!(!ctx.layout.inventory().exists() && !ctx.layout.overview().exists());
        let empty = context(&ctx, &rules, &dir).unwrap();
        assert!(empty.contains(" have <") && !empty.contains("library"));
        let original = super::super::block(&ctx, &Overview::default());
        fs::write(rules.join("AGENTS.md"), &original).unwrap();
        assert!(read().is_empty());
        fs::write(rules.join("AGENTS.override.md"), "自定义").unwrap();
        assert!(read().contains("library"));
        assert_eq!(fs::read_to_string(rules.join("AGENTS.md")).unwrap(), original);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_large_response_cannot_cut_through_a_command() {
        let text = limit(format!("have\n`{}suffix`\n", "中文".repeat(LIMIT)));
        assert!(text.len() <= LIMIT && text.starts_with("have\n") && !text.contains('`'));
    }
}
