//! 从注册表补充运行时候选路径。是否可用和是否可信仍由扫描主流程判断。
use crate::{
    model::Runtime,
    sys,
    win::registry::{self, PYTHON_PEP514_SUBKEYS, RegHive, RegRoot, RegType, RegValue, UNINSTALL_SUBKEYS},
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// 只读扫描 Windows 注册表（三处 `Uninstall`、三处 PEP 514 `Software\Python`、`Software\Node.js`、
/// `Software\JavaSoft`、`Software\Eclipse Adoptium`、`Software\Microsoft\JDK`、`HKCU\Software\GoProgrammingLanguage`），
/// 补充自定义盘符或非标准路径下的运行时候选集（归属与卸载命令交由 `owner::classify` 统一判定）。
pub(super) fn discover_from_registry(reg_root: &RegRoot, only: Option<Runtime>) -> Vec<PathBuf> {
    let want = |rt: Runtime| only.is_none_or(|o| o == rt);
    let mut candidates = Vec::new();

    fn push_root_exes(candidates: &mut Vec<PathBuf>, only: Option<Runtime>, dir: &Path, hint: Option<Runtime>) {
        let rts: &[Runtime] = match &hint {
            Some(rt) => std::slice::from_ref(rt),
            None => &Runtime::ALL,
        };
        for &rt in rts {
            if only.is_none_or(|o| o == rt) {
                for cand in rt.exe_candidates(dir) {
                    if cand.is_file() {
                        candidates.push(cand);
                    }
                }
            }
        }
    }

    // 1. Software\Node.js -> InstallPath & Version（供官方 Node .msi 空 InstallLocation 回退关联）
    let mut node_paths: Vec<(RegHive, Option<String>, PathBuf)> = Vec::new();
    for (hive, subkey) in [
        (RegHive::Hklm, r"Software\Node.js"),
        (RegHive::Hklm, r"Software\WOW6432Node\Node.js"),
        (RegHive::Hkcu, r"Software\Node.js"),
    ] {
        let vals = query_reg_values(reg_root, hive, subkey);
        if let Some(dir) = reg_path(&vals, "InstallPath") {
            push_root_exes(&mut candidates, only, &dir, Some(Runtime::Node));
            node_paths.push((hive, reg_str(&vals, "Version"), dir));
        }
    }

    // 2. 三处 PEP 514 Software\Python\<Company>\<Tag>\InstallPath
    struct Pep514Core {
        hive: RegHive,
        tag: String,
        exe_feature_ver: Option<String>,
        install_dir: PathBuf,
    }
    let mut pep514_cores: Vec<Pep514Core> = Vec::new();
    for &(hive, base_sub) in PYTHON_PEP514_SUBKEYS {
        for company in query_reg_subkeys(reg_root, hive, base_sub) {
            if company.eq_ignore_ascii_case("PyLauncher") {
                continue;
            }
            let comp_sub = format!(r"{base_sub}\{company}");
            for tag in query_reg_subkeys(reg_root, hive, &comp_sub) {
                let tag_sub = format!(r"{comp_sub}\{tag}");
                let ip_sub = format!(r"{tag_sub}\InstallPath");
                let ip_vals = query_reg_values(reg_root, hive, &ip_sub);
                if want(Runtime::Python)
                    && let Some(exe) = reg_path(&ip_vals, "ExecutablePath")
                    && exe.is_file()
                {
                    candidates.push(exe);
                }
                if let Some(dir) = reg_default_path(&ip_vals).or_else(|| reg_path(&ip_vals, "InstallPath")) {
                    push_root_exes(&mut candidates, only, &dir, Some(Runtime::Python));
                    if company.eq_ignore_ascii_case("PythonCore") {
                        let tag_vals = query_reg_values(reg_root, hive, &tag_sub);
                        if !reg_flag_one(&tag_vals, "ManagedByPyManager") {
                            let feat_vals = query_reg_values(reg_root, hive, &format!(r"{tag_sub}\InstalledFeatures"));
                            pep514_cores.push(Pep514Core {
                                hive,
                                tag: tag.clone(),
                                exe_feature_ver: reg_str(&feat_vals, "exe"),
                                install_dir: dir,
                            });
                        }
                    }
                }
            }
        }
    }

    // 3. Java 专属注册表键：JavaSoft、Eclipse Adoptium（及历史键名）、Microsoft\JDK
    for (hive, vendor_root) in [
        (RegHive::Hklm, r"Software\JavaSoft"),
        (RegHive::Hklm, r"Software\WOW6432Node\JavaSoft"),
        (RegHive::Hkcu, r"Software\JavaSoft"),
    ] {
        for kind in ["JDK", "JRE", "Java Development Kit", "Java Runtime Environment"] {
            let kind_sub = format!(r"{vendor_root}\{kind}");
            for ver in query_reg_subkeys(reg_root, hive, &kind_sub) {
                let ver_sub = format!(r"{kind_sub}\{ver}");
                let vals = query_reg_values(reg_root, hive, &ver_sub);
                if let Some(dir) = reg_path(&vals, "JavaHome") {
                    push_root_exes(&mut candidates, only, &dir, Some(Runtime::Java));
                }
                let msi_vals = query_reg_values(reg_root, hive, &format!(r"{ver_sub}\MSI"));
                if let Some(dir) = reg_path(&msi_vals, "INSTALLDIR").or_else(|| reg_path(&msi_vals, "Path")) {
                    push_root_exes(&mut candidates, only, &dir, Some(Runtime::Java));
                }
            }
        }
    }

    for (hive, vendor_root) in [
        (RegHive::Hklm, r"Software\Eclipse Adoptium"),
        (RegHive::Hklm, r"Software\WOW6432Node\Eclipse Adoptium"),
        (RegHive::Hkcu, r"Software\Eclipse Adoptium"),
        (RegHive::Hklm, r"Software\Eclipse Foundation"),
        (RegHive::Hkcu, r"Software\Eclipse Foundation"),
        (RegHive::Hklm, r"Software\AdoptOpenJDK"),
        (RegHive::Hkcu, r"Software\AdoptOpenJDK"),
    ] {
        for kind in ["JDK", "JRE"] {
            let kind_sub = format!(r"{vendor_root}\{kind}");
            for ver in query_reg_subkeys(reg_root, hive, &kind_sub) {
                let ver_sub = format!(r"{kind_sub}\{ver}");
                let ver_vals = query_reg_values(reg_root, hive, &ver_sub);
                if let Some(dir) = reg_path(&ver_vals, "Path").or_else(|| reg_path(&ver_vals, "JavaHome")) {
                    push_root_exes(&mut candidates, only, &dir, Some(Runtime::Java));
                }
                for jvm in query_reg_subkeys(reg_root, hive, &ver_sub) {
                    let msi_sub = format!(r"{ver_sub}\{jvm}\MSI");
                    let msi_vals = query_reg_values(reg_root, hive, &msi_sub);
                    if let Some(dir) = reg_path(&msi_vals, "Path").or_else(|| reg_path(&msi_vals, "INSTALLDIR")) {
                        push_root_exes(&mut candidates, only, &dir, Some(Runtime::Java));
                    }
                }
            }
        }
    }

    for (hive, ms_root) in [
        (RegHive::Hklm, r"Software\Microsoft\JDK"),
        (RegHive::Hklm, r"Software\WOW6432Node\Microsoft\JDK"),
        (RegHive::Hkcu, r"Software\Microsoft\JDK"),
    ] {
        for ver in query_reg_subkeys(reg_root, hive, ms_root) {
            let ver_sub = format!(r"{ms_root}\{ver}");
            let ver_vals = query_reg_values(reg_root, hive, &ver_sub);
            if let Some(dir) = reg_path(&ver_vals, "Path").or_else(|| reg_path(&ver_vals, "JavaHome")) {
                push_root_exes(&mut candidates, only, &dir, Some(Runtime::Java));
            }
            for jvm in query_reg_subkeys(reg_root, hive, &ver_sub) {
                let msi_vals = query_reg_values(reg_root, hive, &format!(r"{ver_sub}\{jvm}\MSI"));
                if let Some(dir) = reg_path(&msi_vals, "Path").or_else(|| reg_path(&msi_vals, "INSTALLDIR")) {
                    push_root_exes(&mut candidates, only, &dir, Some(Runtime::Java));
                }
            }
        }
    }

    // 4. Go 专属注册表键：HKCU\Software\GoProgrammingLanguage -> installLocation
    for hive in [RegHive::Hkcu, RegHive::Hklm] {
        let vals = query_reg_values(reg_root, hive, r"Software\GoProgrammingLanguage");
        if let Some(dir) = reg_path(&vals, "installLocation") {
            push_root_exes(&mut candidates, only, &dir, Some(Runtime::Go));
        }
    }

    // 5. 三处 Uninstall（必须跳过 SystemComponent == 1 的子 MSI / 更新器！）
    for &(hive, uninstall_sub) in UNINSTALL_SUBKEYS {
        for key_name in query_reg_subkeys(reg_root, hive, uninstall_sub) {
            let sub = format!(r"{uninstall_sub}\{key_name}");
            let vals = query_reg_values(reg_root, hive, &sub);
            if reg_flag_one(&vals, "SystemComponent") || reg_flag_one(&vals, "NoRemove") {
                continue;
            }
            let display_name = reg_str(&vals, "DisplayName").unwrap_or_default();
            if display_name.eq_ignore_ascii_case("Python Install Manager")
                || display_name.eq_ignore_ascii_case("Python Launcher")
            {
                continue;
            }
            let display_version = reg_str(&vals, "DisplayVersion");
            let publisher = reg_str(&vals, "Publisher");
            let uninstall_string = reg_str(&vals, "QuietUninstallString").or_else(|| reg_str(&vals, "UninstallString"));

            let mut loc = reg_path(&vals, "InstallLocation");
            if loc.is_none() && display_name.to_ascii_lowercase().starts_with("node.js") {
                loc = node_paths
                    .iter()
                    .find(|(h, v, _)| *h == hive && (*v == display_version || v.is_none()))
                    .or_else(|| node_paths.first())
                    .map(|(_, _, p)| p.clone());
            }
            if loc.is_none() {
                if let Some(bpk) = reg_str(&vals, "BundleProviderKey")
                    && let Some(win_ver) = bpk.strip_prefix("CPython-").or_else(|| bpk.strip_prefix("cpython-"))
                {
                    loc = pep514_cores
                        .iter()
                        .find(|c| c.hive == hive && c.tag.eq_ignore_ascii_case(win_ver))
                        .or_else(|| pep514_cores.iter().find(|c| c.tag.eq_ignore_ascii_case(win_ver)))
                        .map(|c| c.install_dir.clone());
                } else if publisher.as_deref().is_some_and(|p| p.eq_ignore_ascii_case("Python Software Foundation"))
                    && display_version.is_some()
                {
                    loc = pep514_cores
                        .iter()
                        .find(|c| c.exe_feature_ver == display_version)
                        .map(|c| c.install_dir.clone());
                }
            }
            if loc.is_none()
                && let Some(raw_uninst) = uninstall_string.as_deref()
                && let Some(uninst_exe) = extract_quoted_or_plain_exe(raw_uninst)
                && uninst_exe
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().starts_with("uninstall-"))
            {
                loc = uninst_exe.parent().map(Path::to_owned);
            }

            let Some(install_dir) = loc else { continue };
            let real_dir = sys::real_path(&install_dir);
            push_root_exes(&mut candidates, only, &real_dir, None);
        }
    }

    fn reg_flag_one(map: &BTreeMap<String, RegValue>, key: &str) -> bool {
        let Some((_, val)) = map.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)) else { return false };
        if let Some(raw) = val.raw_bytes.as_deref()
            && raw.len() == 4
            && u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) == 1
        {
            return true;
        }
        let t = val.text.trim();
        t == "1" || t.eq_ignore_ascii_case("0x1") || t.eq_ignore_ascii_case("0x00000001")
    }

    fn reg_str(map: &BTreeMap<String, RegValue>, key: &str) -> Option<String> {
        let (_, val) = map.iter().find(|(k, _)| k.eq_ignore_ascii_case(key))?;
        let text = if val.kind == RegType::ExpandSz { expand_win_vars(&val.text) } else { val.text.clone() };
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    fn reg_path(map: &BTreeMap<String, RegValue>, key: &str) -> Option<PathBuf> {
        let raw = reg_str(map, key)?;
        let unquoted = raw.trim_matches('"').trim();
        sys::noted_path(unquoted)
    }

    fn reg_default_path(map: &BTreeMap<String, RegValue>) -> Option<PathBuf> {
        reg_path(map, "").or_else(|| reg_path(map, "(Default)"))
    }

    fn extract_quoted_or_plain_exe(cmd: &str) -> Option<PathBuf> {
        let trimmed = cmd.trim();
        let exe_part = if let Some(rest) = trimmed.strip_prefix('"') {
            rest.split('"').next()?
        } else {
            trimmed.split_whitespace().next()?
        };
        sys::noted_path(exe_part)
    }

    candidates
}

fn expand_win_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let name = &after[..end];
            if !name.is_empty()
                && let Some(val) = std::env::var_os(name)
            {
                out.push_str(&val.to_string_lossy());
            } else {
                out.push('%');
                out.push_str(name);
                out.push('%');
            }
            rest = &after[end + 1..];
        } else {
            out.push('%');
            out.push_str(after);
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn query_reg_subkeys(root: &RegRoot, hive: RegHive, subkey: &str) -> Vec<String> {
    registry::list_subkeys(root, hive, subkey).unwrap_or_default()
}

fn query_reg_values(root: &RegRoot, hive: RegHive, subkey: &str) -> BTreeMap<String, RegValue> {
    registry::read_values(root, hive, subkey).unwrap_or_default()
}
