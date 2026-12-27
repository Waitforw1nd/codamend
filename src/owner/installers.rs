//! 从系统安装项、厂商注册表和安装器账本识别来源。单测和发布版共用注册表读取实现。
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ffi::c_void,
    fs,
    path::{Path, PathBuf},
    ptr,
    sync::OnceLock,
};

use super::{Env, InstallerEntry, Runtime, WindowsPackageSource, guarded, installed, project};
use crate::{
    sys,
    win::registry::{self, PYTHON_PEP514_SUBKEYS, RegHive, RegRoot, RegValue, UNINSTALL_SUBKEYS},
};

/// 优先使用调用方的安装记录。隔离根下的数据会随测试用例改变，不能缓存。
pub(super) fn for_lookup<'a>(known: &'a [InstallerEntry], home: &Path) -> Cow<'a, [InstallerEntry]> {
    if !known.is_empty() {
        return Cow::Borrowed(known);
    }
    let Ok(reg_root) = RegRoot::from_env() else { return Cow::Borrowed(&[]) };
    #[cfg(test)]
    if !reg_root.is_redirected() {
        // 单元测试未设 `CODAMEND_TEST_REG_ROOT` 且未传 `installers` 时不隐式读取宿主机真实注册表，保持纯路径测试确定性。
        return Cow::Borrowed(&[]);
    }
    if !reg_root.is_redirected() {
        static REAL_CACHE: OnceLock<Vec<InstallerEntry>> = OnceLock::new();
        // 一轮扫描可能识别数百个候选，直接借用已有快照，避免逐份深拷贝全部安装记录。
        return Cow::Borrowed(REAL_CACHE.get_or_init(|| system_installers(home)));
    }
    Cow::Owned(discover_installers(&reg_root, home, &|k| sys::env(k).map(PathBuf::from)))
}

/// 用当前环境（自动兼容 `CODAMEND_TEST_REG_ROOT`）只读发现 Windows 注册表安装项。
#[allow(dead_code)]
pub fn system_installers(home: &Path) -> Vec<InstallerEntry> {
    let reg_root = RegRoot::from_env().unwrap_or_default();
    discover_installers(&reg_root, home, &|k| sys::env(k).map(PathBuf::from))
}

/// 只读聚合三处 `Uninstall`、厂商专属键（Node.js / PEP 514 / Java / Go）、`winget` `installed.db` 与 `Chocolatey` 账本。
pub fn discover_installers(reg_root: &RegRoot, home: &Path, env: Env) -> Vec<InstallerEntry> {
    let node_fallbacks = read_node_vendor_keys(reg_root, home, env);
    let go_fallback = read_go_vendor_key(reg_root, home, env);
    let java_fallbacks = read_java_vendor_keys(reg_root, home, env);
    let pep514 = read_pep514_records(reg_root, home, env);

    let local_appdata = env("LOCALAPPDATA").unwrap_or_else(|| home.join("AppData/Local"));
    let winget_db = load_winget_product_codes(&local_appdata);
    let choco = load_chocolatey_ledger(home, env);

    let mut entries: Vec<InstallerEntry> = Vec::new();
    let mut seen_pymanager_locs: BTreeSet<String> = BTreeSet::new();
    let mut seen_locs: BTreeSet<String> = BTreeSet::new();

    for &(hive, subkey_base) in UNINSTALL_SUBKEYS {
        let is_machine_wide = hive == RegHive::Hklm;
        let is_wow6432 = subkey_base.to_ascii_lowercase().contains("wow6432node");
        let subkeys = registry::list_subkeys(reg_root, hive, subkey_base).unwrap_or_default();
        for key_name in subkeys {
            let full_sub = format!(r"{subkey_base}\{key_name}");
            let Ok(vals) = registry::read_values(reg_root, hive, &full_sub) else { continue };
            if vals.is_empty() {
                continue;
            }
            // 过滤 `SystemComponent == 1`（如 Python Burn 拆出的 9 个子 MSI、Java Auto Updater）及 `NoRemove == 1`。
            if dword_is_one(&vals, "SystemComponent") || dword_is_one(&vals, "NoRemove") {
                continue;
            }

            let display_name = str_val(&vals, "DisplayName", home, env).unwrap_or_default();
            let display_version = str_val(&vals, "DisplayVersion", home, env);
            let publisher = str_val(&vals, "Publisher", home, env);
            let is_msi = dword_is_one(&vals, "WindowsInstaller");
            let managed_by_pymanager =
                dword_is_one(&vals, "ManagedByPyManager") || key_name.to_ascii_lowercase().starts_with("pymanager-");
            let winget_pkg_id = str_val(&vals, "WinGetPackageIdentifier", home, env);
            let winget_inst_type = str_val(&vals, "WinGetInstallerType", home, env);
            let bundle_provider = str_val(&vals, "BundleProviderKey", home, env);

            let mut install_loc = str_val(&vals, "InstallLocation", home, env).and_then(|s| clean_install_path(&s));

            // 1. Node.js 官方 `.msi`：`InstallLocation` 恒为空，回退 `HKLM\Software\Node.js\InstallPath` 按 `Version == DisplayVersion` 关联。
            if install_loc.is_none() && is_node_arp(&display_name) {
                install_loc = match_node_fallback(&node_fallbacks, display_version.as_deref(), is_wow6432);
            }

            // 2. Python 传统 32 位 WiX Burn `.exe`：无 `InstallLocation`，经 PEP 514 `PythonCore\<WinVer>\InstallPath` 关联。
            if install_loc.is_none()
                && !is_msi
                && !managed_by_pymanager
                && is_python_burn_arp(&display_name, publisher.as_deref(), bundle_provider.as_deref())
            {
                install_loc = match_python_burn_pep514(
                    &pep514,
                    is_machine_wide,
                    bundle_provider.as_deref(),
                    display_version.as_deref(),
                    &display_name,
                );
            }

            // 3. Go 官方 `.msi` 兜底：`HKCU\Software\GoProgrammingLanguage\installLocation`。
            if install_loc.is_none() && display_name.to_ascii_lowercase().starts_with("go programming language") {
                install_loc = go_fallback.clone();
            }

            // 4. JDK / JRE 官方 `.msi` 兜底：Temurin / Microsoft OpenJDK / Oracle JavaSoft 专属键。
            if install_loc.is_none()
                && let Some(ver) = display_version.as_deref()
            {
                install_loc = match_java_fallback(&java_fallbacks, &display_name, publisher.as_deref(), ver);
            }

            let Some(install_location) = install_loc else { continue };
            let norm_loc = norm_key(&install_location);

            let quiet_uninstall = str_val(&vals, "QuietUninstallString", home, env);
            let raw_uninstall = str_val(&vals, "UninstallString", home, env);
            // 防弹窗铁律：非 MSI 安装包只采用 `QuietUninstallString` 或已自带无交互参数的命令。
            let uninstall_string = if is_msi || managed_by_pymanager {
                quiet_uninstall.or(raw_uninstall)
            } else {
                quiet_uninstall.or_else(|| raw_uninstall.filter(|s| has_silent_flag(s)))
            };

            let low_key = key_name.to_ascii_lowercase();
            let managed_by = if managed_by_pymanager {
                let tag = display_version
                    .clone()
                    .or_else(|| {
                        install_location
                            .file_name()
                            .and_then(|n| n.to_str())
                            .and_then(|n| n.strip_prefix("pythoncore-"))
                            .map(str::to_owned)
                    })
                    .or_else(|| key_name.strip_prefix("pymanager-").map(str::to_owned))
                    .unwrap_or_default();
                seen_pymanager_locs.insert(norm_loc.clone());
                Some(WindowsPackageSource::PythonManager { tag, uninstall_command: uninstall_string.clone() })
            } else if winget_pkg_id.is_some()
                || winget_inst_type.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("portable"))
            {
                Some(WindowsPackageSource::Winget {
                    id: winget_pkg_id.unwrap_or_default(),
                    product_code: Some(key_name.clone()),
                })
            } else if let Some(winget_id) = winget_db.get(&low_key) {
                Some(WindowsPackageSource::Winget { id: winget_id.clone(), product_code: Some(key_name.clone()) })
            } else if let Some(packages) = choco.match_arp_or_loc(&low_key, &norm_loc) {
                Some(WindowsPackageSource::Chocolatey { packages })
            } else {
                Some(WindowsPackageSource::OfficialInstaller)
            };

            seen_locs.insert(norm_loc);
            entries.push(InstallerEntry {
                install_location,
                display_name,
                display_version,
                publisher,
                key_name,
                uninstall_string,
                is_msi,
                is_machine_wide,
                managed_by,
            });
        }
    }

    // 补充仅在 PEP 514 中标记了 `ManagedByPyManager == 1` 而未出现在 `Uninstall\pymanager-*` 的条目。
    for rec in &pep514 {
        if !rec.managed_by_pymanager {
            continue;
        }
        let norm_loc = norm_key(&rec.install_location);
        if seen_pymanager_locs.contains(&norm_loc) || seen_locs.contains(&norm_loc) {
            continue;
        }
        seen_locs.insert(norm_loc);
        entries.push(InstallerEntry {
            install_location: rec.install_location.clone(),
            display_name: rec.display_name.clone().unwrap_or_else(|| format!("Python {}", rec.tag)),
            display_version: rec.version.clone().or_else(|| Some(rec.tag.clone())),
            publisher: Some("Python Software Foundation".into()),
            key_name: format!("pymanager-{}", rec.tag),
            uninstall_string: None,
            is_msi: false,
            is_machine_wide: rec.is_machine_wide,
            managed_by: Some(WindowsPackageSource::PythonManager { tag: rec.tag.clone(), uninstall_command: None }),
        });
    }

    // 补充无 ARP 登记项的外部解压型 Chocolatey 包（如 `openjdk` 的 `lib\openjdk\*.zip.txt` 记录解压至 `C:\Program Files\OpenJDK\jdk-...`）。
    for (loc, packages) in choco.external_zip_installs {
        let norm_loc = norm_key(&loc);
        if seen_locs.contains(&norm_loc) {
            continue;
        }
        seen_locs.insert(norm_loc);
        let pkg_label = packages.last().cloned().unwrap_or_else(|| "chocolatey".into());
        entries.push(InstallerEntry {
            install_location: loc,
            display_name: pkg_label.clone(),
            display_version: None,
            publisher: None,
            key_name: pkg_label,
            uninstall_string: None,
            is_msi: false,
            is_machine_wide: true,
            managed_by: Some(WindowsPackageSource::Chocolatey { packages }),
        });
    }

    entries
}

fn get_val_ci<'a>(map: &'a BTreeMap<String, RegValue>, name: &str) -> Option<&'a RegValue> {
    map.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v)
}

fn expand_reg_val(v: &RegValue, home: &Path, env: Env) -> Option<String> {
    let trimmed = v.text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !v.kind.expands_vars() {
        return Some(trimmed.to_owned());
    }
    // `win::registry::read_values` 保留未展开的 `%VAR%` 原文；`REG_EXPAND_SZ` 需先按传入 `env` 与进程环境展开。
    let lookup = |name: &str| -> Option<String> {
        env(name)
            .or_else(|| env(&name.to_ascii_uppercase()))
            .map(|p| p.display().to_string())
            .or_else(|| name.eq_ignore_ascii_case("USERPROFILE").then(|| home.display().to_string()))
            .or_else(|| sys::env(name).and_then(|v| v.into_string().ok()))
    };
    let (expanded, _) = crate::win::vars::expand_percent(trimmed, &lookup);
    let out = expanded.trim();
    (!out.is_empty()).then(|| out.to_owned())
}

fn str_val(map: &BTreeMap<String, RegValue>, name: &str, home: &Path, env: Env) -> Option<String> {
    let v = get_val_ci(map, name)?;
    expand_reg_val(v, home, env)
}

fn dword_is_one(map: &BTreeMap<String, RegValue>, name: &str) -> bool {
    let Some(v) = get_val_ci(map, name) else { return false };
    if let Some(bytes) = v.raw_bytes.as_deref()
        && bytes.len() == 4
    {
        return u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) == 1;
    }
    let t = v.text.trim();
    t == "1" || t.eq_ignore_ascii_case("0x1") || t.eq_ignore_ascii_case("0x00000001")
}

fn clean_install_path(raw: &str) -> Option<PathBuf> {
    let unquoted = raw.trim().trim_matches('"').trim();
    if unquoted.is_empty() {
        return None;
    }
    let p = Path::new(unquoted);
    if !p.is_absolute() {
        return None;
    }
    if p.exists() {
        Some(sys::real_path(p))
    } else {
        let norm = unquoted.replace('/', r"\");
        let trimmed = if norm.len() > 3 { norm.trim_end_matches('\\') } else { norm.as_str() };
        Some(PathBuf::from(trimmed))
    }
}

fn norm_key(p: &Path) -> String {
    p.display().to_string().replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
}

fn has_silent_flag(cmd: &str) -> bool {
    let low = cmd.to_ascii_lowercase();
    ["/quiet", "/qn", "--silent", "--yes", "/verysilent"].iter().any(|f| low.contains(f))
        || cmd.split_whitespace().any(|tok| tok == "/S" || tok == "/s")
}

#[derive(Clone)]
struct NodeVendorRecord {
    install_path: PathBuf,
    version: Option<String>,
    is_wow6432: bool,
}

fn read_node_vendor_keys(reg_root: &RegRoot, home: &Path, env: Env) -> Vec<NodeVendorRecord> {
    let mut out = Vec::new();
    for (sub, is_wow) in [
        (r"Software\Node.js", false),
        (r"Software\WOW6432Node\Node.js", true),
        (r"Software\WOW6432Node\Software\Node.js", true),
    ] {
        let Ok(vals) = registry::read_values(reg_root, RegHive::Hklm, sub) else { continue };
        if let Some(loc) = str_val(&vals, "InstallPath", home, env).and_then(|s| clean_install_path(&s)) {
            out.push(NodeVendorRecord {
                install_path: loc,
                version: str_val(&vals, "Version", home, env),
                is_wow6432: is_wow,
            });
        }
    }
    out
}

fn is_node_arp(display_name: &str) -> bool {
    let low = display_name.trim().to_ascii_lowercase();
    low == "node.js" || low.starts_with("node.js ")
}

fn match_node_fallback(records: &[NodeVendorRecord], arp_ver: Option<&str>, is_wow6432: bool) -> Option<PathBuf> {
    if let Some(v) = arp_ver {
        if let Some(r) = records
            .iter()
            .find(|r| r.is_wow6432 == is_wow6432 && r.version.as_deref().is_some_and(|rv| rv.eq_ignore_ascii_case(v)))
        {
            return Some(r.install_path.clone());
        }
        if let Some(r) = records.iter().find(|r| r.version.as_deref().is_some_and(|rv| rv.eq_ignore_ascii_case(v))) {
            return Some(r.install_path.clone());
        }
    }
    records.iter().find(|r| r.is_wow6432 == is_wow6432 && r.version.is_none()).map(|r| r.install_path.clone())
}

fn read_go_vendor_key(reg_root: &RegRoot, home: &Path, env: Env) -> Option<PathBuf> {
    for hive in [RegHive::Hkcu, RegHive::Hklm] {
        if let Ok(Some(val)) =
            registry::read_value(reg_root, hive, r"Software\GoProgrammingLanguage", "installLocation")
            && let Some(expanded) = expand_reg_val(&val, home, env)
            && let Some(p) = clean_install_path(&expanded)
        {
            return Some(p);
        }
    }
    None
}

struct JavaVendorRecord {
    vendor: &'static str,
    version: String,
    install_path: PathBuf,
}

fn read_java_vendor_keys(reg_root: &RegRoot, home: &Path, env: Env) -> Vec<JavaVendorRecord> {
    let mut out = Vec::new();
    for hive in [RegHive::Hklm, RegHive::Hkcu] {
        for (vendor, base) in [
            ("adoptium", r"Software\Eclipse Adoptium\JDK"),
            ("adoptium", r"Software\Eclipse Adoptium\JRE"),
            ("adoptium", r"Software\Eclipse Foundation\JDK"),
            ("adoptium", r"Software\AdoptOpenJDK\JDK"),
            ("microsoft", r"Software\Microsoft\JDK"),
        ] {
            for ver in registry::list_subkeys(reg_root, hive, base).unwrap_or_default() {
                let msi_sub = format!(r"{base}\{ver}\hotspot\MSI");
                if let Ok(Some(val)) = registry::read_value(reg_root, hive, &msi_sub, "Path")
                    && let Some(expanded) = expand_reg_val(&val, home, env)
                    && let Some(loc) = clean_install_path(&expanded)
                {
                    out.push(JavaVendorRecord { vendor, version: ver, install_path: loc });
                }
            }
        }
        for base in [
            r"Software\JavaSoft\JDK",
            r"Software\JavaSoft\JRE",
            r"Software\JavaSoft\Java Development Kit",
            r"Software\JavaSoft\Java Runtime Environment",
            r"Software\WOW6432Node\JavaSoft\Java Development Kit",
            r"Software\WOW6432Node\JavaSoft\Java Runtime Environment",
        ] {
            for ver in registry::list_subkeys(reg_root, hive, base).unwrap_or_default() {
                let ver_sub = format!(r"{base}\{ver}");
                let loc = registry::read_value(reg_root, hive, &ver_sub, "JavaHome")
                    .ok()
                    .flatten()
                    .and_then(|v| expand_reg_val(&v, home, env))
                    .and_then(|s| clean_install_path(&s))
                    .or_else(|| {
                        registry::read_value(reg_root, hive, &format!(r"{ver_sub}\MSI"), "INSTALLDIR")
                            .ok()
                            .flatten()
                            .and_then(|v| expand_reg_val(&v, home, env))
                            .and_then(|s| clean_install_path(&s))
                    });
                if let Some(loc) = loc {
                    out.push(JavaVendorRecord { vendor: "oracle", version: ver, install_path: loc });
                }
            }
        }
    }
    out
}

fn match_java_fallback(
    records: &[JavaVendorRecord],
    display_name: &str,
    publisher: Option<&str>,
    arp_ver: &str,
) -> Option<PathBuf> {
    let low_name = display_name.to_ascii_lowercase();
    let low_pub = publisher.unwrap_or_default().to_ascii_lowercase();
    let want_vendor = if low_name.contains("temurin")
        || low_name.contains("adopt")
        || low_pub.contains("adopt")
        || low_pub.contains("eclipse")
    {
        "adoptium"
    } else if low_name.contains("microsoft") || low_pub.contains("microsoft") {
        "microsoft"
    } else if low_name.contains("java") || low_pub.contains("oracle") {
        "oracle"
    } else {
        return None;
    };
    records
        .iter()
        .find(|r| {
            r.vendor == want_vendor
                && (r.version.eq_ignore_ascii_case(arp_ver)
                    || r.version.starts_with(arp_ver)
                    || arp_ver.starts_with(&r.version))
        })
        .map(|r| r.install_path.clone())
}

struct Pep514Record {
    is_machine_wide: bool,
    company: String,
    tag: String,
    install_location: PathBuf,
    version: Option<String>,
    exe_feature_version: Option<String>,
    display_name: Option<String>,
    managed_by_pymanager: bool,
}

fn read_pep514_records(reg_root: &RegRoot, home: &Path, env: Env) -> Vec<Pep514Record> {
    let mut out = Vec::new();
    for &(hive, pep_base) in PYTHON_PEP514_SUBKEYS {
        let is_machine_wide = hive == RegHive::Hklm;
        for company in registry::list_subkeys(reg_root, hive, pep_base).unwrap_or_default() {
            let comp_sub = format!(r"{pep_base}\{company}");
            for tag in registry::list_subkeys(reg_root, hive, &comp_sub).unwrap_or_default() {
                let tag_sub = format!(r"{comp_sub}\{tag}");
                let tag_vals = registry::read_values(reg_root, hive, &tag_sub).unwrap_or_default();
                let ip_vals =
                    registry::read_values(reg_root, hive, &format!(r"{tag_sub}\InstallPath")).unwrap_or_default();
                let loc = str_val(&ip_vals, "", home, env)
                    .or_else(|| str_val(&ip_vals, "(Default)", home, env))
                    .and_then(|s| clean_install_path(&s))
                    .or_else(|| {
                        str_val(&ip_vals, "ExecutablePath", home, env)
                            .and_then(|exe| Path::new(&exe).parent().map(Path::to_owned))
                            .and_then(|d| clean_install_path(&d.display().to_string()))
                    });
                let Some(install_location) = loc else { continue };
                let feat_vals =
                    registry::read_values(reg_root, hive, &format!(r"{tag_sub}\InstalledFeatures")).unwrap_or_default();
                out.push(Pep514Record {
                    is_machine_wide,
                    company: company.clone(),
                    tag: tag.clone(),
                    install_location,
                    version: str_val(&tag_vals, "Version", home, env)
                        .or_else(|| str_val(&tag_vals, "SysVersion", home, env)),
                    exe_feature_version: str_val(&feat_vals, "exe", home, env),
                    display_name: str_val(&tag_vals, "DisplayName", home, env),
                    managed_by_pymanager: dword_is_one(&tag_vals, "ManagedByPyManager"),
                });
            }
        }
    }
    out
}

fn is_python_burn_arp(display_name: &str, publisher: Option<&str>, bundle_provider: Option<&str>) -> bool {
    if bundle_provider.is_some_and(|b| b.to_ascii_lowercase().starts_with("cpython-")) {
        return true;
    }
    let low_name = display_name.to_ascii_lowercase();
    if !low_name.starts_with("python ") || low_name.contains("launcher") || low_name.contains("manager") {
        return false;
    }
    publisher.is_some_and(|p| p.to_ascii_lowercase().contains("python software foundation"))
}

fn match_python_burn_pep514(
    pep514: &[Pep514Record],
    is_machine_wide: bool,
    bundle_provider: Option<&str>,
    arp_display_ver: Option<&str>,
    arp_display_name: &str,
) -> Option<PathBuf> {
    let candidates: Vec<&Pep514Record> =
        pep514.iter().filter(|r| !r.managed_by_pymanager && r.company.eq_ignore_ascii_case("PythonCore")).collect();

    // 首选：`BundleProviderKey == "CPython-<WinVer>"` 且同为 `HKCU` 或 `HKLM`（机器级 Burn 在 `HKLM\Software\WOW6432Node`，PEP 514 在 `HKLM\Software\Python`）。
    if let Some(bp) = bundle_provider
        && let Some(want_tag) = bp.strip_prefix("CPython-").or_else(|| bp.strip_prefix("cpython-"))
    {
        if let Some(rec) =
            candidates.iter().find(|r| r.is_machine_wide == is_machine_wide && r.tag.eq_ignore_ascii_case(want_tag))
        {
            return Some(rec.install_location.clone());
        }
        if let Some(rec) = candidates.iter().find(|r| r.tag.eq_ignore_ascii_case(want_tag)) {
            return Some(rec.install_location.clone());
        }
    }

    // 次选：`InstalledFeatures\exe == DisplayVersion`（如 `3.12.10150.0`）。
    if let Some(dv) = arp_display_ver
        && let Some(rec) = candidates.iter().find(|r| {
            r.is_machine_wide == is_machine_wide
                && r.exe_feature_version.as_deref().is_some_and(|ev| ev.eq_ignore_ascii_case(dv))
        })
    {
        return Some(rec.install_location.clone());
    }

    // 兜底：同作用域下 `Version`（如 `3.12.10`）与 `DisplayName`（`Python 3.12.10 ...`）匹配。
    let low_name = arp_display_name.to_ascii_lowercase();
    candidates
        .iter()
        .find(|r| {
            r.is_machine_wide == is_machine_wide
                && r.version
                    .as_deref()
                    .is_some_and(|v| low_name.starts_with(&format!("python {}", v.to_ascii_lowercase())))
        })
        .map(|r| r.install_location.clone())
}

// ===================== Winget `installed.db` 只读加载（动态 `System32\winsqlite3.dll` + 100% 零字节写原目录） =====================

type SqliteOpenV2Fn = unsafe extern "system" fn(*const u8, *mut *mut c_void, i32, *const u8) -> i32;
type SqlitePrepareV2Fn =
    unsafe extern "system" fn(*mut c_void, *const u8, i32, *mut *mut c_void, *mut *const u8) -> i32;
type SqliteStepFn = unsafe extern "system" fn(*mut c_void) -> i32;
type SqliteColTextFn = unsafe extern "system" fn(*mut c_void, i32) -> *const u8;
type SqliteColBytesFn = unsafe extern "system" fn(*mut c_void, i32) -> i32;
type SqliteFinalizeFn = unsafe extern "system" fn(*mut c_void) -> i32;
type SqliteCloseFn = unsafe extern "system" fn(*mut c_void) -> i32;

struct WinSqlite {
    open_v2: SqliteOpenV2Fn,
    prepare_v2: SqlitePrepareV2Fn,
    step: SqliteStepFn,
    column_text: SqliteColTextFn,
    column_bytes: SqliteColBytesFn,
    finalize: SqliteFinalizeFn,
    close: SqliteCloseFn,
}

// 函数指针来自进程生存期内常驻的 `System32\winsqlite3.dll`，线程安全。
unsafe impl Send for WinSqlite {}
unsafe impl Sync for WinSqlite {}

const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
const SQLITE_OK: i32 = 0;
const SQLITE_ROW: i32 = 100;
const SQLITE_OPEN_READONLY: i32 = 0x0000_0001;
const SQLITE_OPEN_NOMUTEX: i32 = 0x0000_8000;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(lpLibFileName: *const u16, hFile: *mut c_void, dwFlags: u32) -> *mut c_void;
    fn GetProcAddress(hModule: *mut c_void, lpProcName: *const u8) -> *mut c_void;
}

fn load_winsqlite() -> Option<&'static WinSqlite> {
    static API: OnceLock<Option<WinSqlite>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let dll_wide: Vec<u16> = "winsqlite3.dll\0".encode_utf16().collect();
        let hmod = LoadLibraryExW(dll_wide.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if hmod.is_null() {
            return None;
        }
        let sym = |name: &std::ffi::CStr| -> Option<*mut c_void> {
            let p = GetProcAddress(hmod, name.as_ptr().cast::<u8>());
            (!p.is_null()).then_some(p)
        };
        Some(WinSqlite {
            open_v2: std::mem::transmute::<*mut c_void, SqliteOpenV2Fn>(sym(c"sqlite3_open_v2")?),
            prepare_v2: std::mem::transmute::<*mut c_void, SqlitePrepareV2Fn>(sym(c"sqlite3_prepare_v2")?),
            step: std::mem::transmute::<*mut c_void, SqliteStepFn>(sym(c"sqlite3_step")?),
            column_text: std::mem::transmute::<*mut c_void, SqliteColTextFn>(sym(c"sqlite3_column_text")?),
            column_bytes: std::mem::transmute::<*mut c_void, SqliteColBytesFn>(sym(c"sqlite3_column_bytes")?),
            finalize: std::mem::transmute::<*mut c_void, SqliteFinalizeFn>(sym(c"sqlite3_finalize")?),
            close: std::mem::transmute::<*mut c_void, SqliteCloseFn>(
                sym(c"sqlite3_close_v2").or_else(|| sym(c"sqlite3_close"))?,
            ),
        })
    })
    .as_ref()
}

struct TempDirCleanup(PathBuf);
impl Drop for TempDirCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn load_winget_product_codes(local_appdata: &Path) -> BTreeMap<String, String> {
    let mut dbs = Vec::new();
    // 1. 桌面 MSIX 打包版：`%LocalAppData%\Packages\Microsoft.DesktopAppInstaller_8wekyb3d8bbwe\LocalState\*\installed.db`
    let packaged_state = local_appdata.join(r"Packages\Microsoft.DesktopAppInstaller_8wekyb3d8bbwe\LocalState");
    for sub in fs::read_dir(&packaged_state).into_iter().flatten().flatten() {
        let db = sub.path().join("installed.db");
        if db.is_file() {
            dbs.push(db);
        }
    }
    // 2. Server / 非打包版：`%LocalAppData%\Microsoft\WinGet\State\*\*\installed.db`（兼顾单层 `State\*\installed.db`）
    let unpacked_state = local_appdata.join(r"Microsoft\WinGet\State");
    for s1 in fs::read_dir(&unpacked_state).into_iter().flatten().flatten() {
        let p1 = s1.path();
        let direct = p1.join("installed.db");
        if direct.is_file() {
            dbs.push(direct);
        }
        for s2 in fs::read_dir(&p1).into_iter().flatten().flatten() {
            let db = s2.path().join("installed.db");
            if db.is_file() {
                dbs.push(db);
            }
        }
    }

    let mut map = BTreeMap::new();
    for db in dbs {
        query_single_winget_db(&db, &mut map);
    }
    map
}

/// 先将 `installed.db` 纯只读读入内存并写到 `sys::temp_dir("run")` 私有副本，再交由 `winsqlite3.dll` 只读查询，
/// 从物理上杜绝在用户 `Packages\...` 或 `WinGet\State\...` 目录下产生任何 `-wal` / `-shm` / `-journal` 文件。
fn query_single_winget_db(db_path: &Path, out: &mut BTreeMap<String, String>) {
    let Some(bytes) = sys::read_file(db_path) else { return };
    if !bytes.starts_with(b"SQLite format 3\0") {
        return;
    }
    let Some(api) = load_winsqlite() else { return };

    let tmp_dir = sys::temp_dir("run");
    let _guard = TempDirCleanup(tmp_dir.clone());
    let tmp_db = tmp_dir.join("installed.db");
    if fs::write(&tmp_db, &bytes).is_err() {
        return;
    }
    let Some(tmp_str) = tmp_db.to_str() else { return };
    if tmp_str.as_bytes().contains(&0) {
        return;
    }
    let mut c_path = Vec::with_capacity(tmp_str.len() + 1);
    c_path.extend_from_slice(tmp_str.as_bytes());
    c_path.push(0);

    unsafe {
        let mut db: *mut c_void = ptr::null_mut();
        if (api.open_v2)(c_path.as_ptr(), &mut db, SQLITE_OPEN_READONLY | SQLITE_OPEN_NOMUTEX, ptr::null()) != SQLITE_OK
            || db.is_null()
        {
            if !db.is_null() {
                (api.close)(db);
            }
            return;
        }

        const FULL_SQL: &[u8] = b"SELECT lower(p.productcode), COALESCE(i.id, '') \
            FROM productcodes p \
            LEFT JOIN productcodes_map pm ON pm.productcode = p.rowid \
            LEFT JOIN manifest m ON m.rowid = pm.manifest \
            LEFT JOIN ids i ON i.rowid = m.id;\0";
        const FALLBACK_SQL: &[u8] = b"SELECT lower(productcode), '' FROM productcodes;\0";

        let mut stmt: *mut c_void = ptr::null_mut();
        let mut rc = (api.prepare_v2)(db, FULL_SQL.as_ptr(), -1, &mut stmt, ptr::null_mut());
        if rc != SQLITE_OK || stmt.is_null() {
            if !stmt.is_null() {
                (api.finalize)(stmt);
                stmt = ptr::null_mut();
            }
            rc = (api.prepare_v2)(db, FALLBACK_SQL.as_ptr(), -1, &mut stmt, ptr::null_mut());
        }

        if rc == SQLITE_OK && !stmt.is_null() {
            while (api.step)(stmt) == SQLITE_ROW {
                let code = read_col_str(api, stmt, 0);
                let id = read_col_str(api, stmt, 1);
                if !code.is_empty() {
                    out.entry(code).or_insert(id);
                }
            }
            (api.finalize)(stmt);
        }
        (api.close)(db);
    }
}

unsafe fn read_col_str(api: &WinSqlite, stmt: *mut c_void, col: i32) -> String {
    unsafe {
        let ptr = (api.column_text)(stmt, col);
        let len = (api.column_bytes)(stmt, col);
        if ptr.is_null() || len <= 0 {
            return String::new();
        }
        let slice = std::slice::from_raw_parts(ptr, len as usize);
        String::from_utf8_lossy(slice).trim().to_owned()
    }
}

// ===================== Chocolatey `.nuspec` + `.chocolatey\*\.registry` XML + `lib\*\*.txt` 只读解析 =====================

#[derive(Default)]
struct ChocoLedger {
    /// 小写 ARP 子键名 -> 卸载包列表（含依赖它的同族空元包，不含 `-x`）
    arp_key_to_pkgs: BTreeMap<String, Vec<String>>,
    /// 归一化安装路径 -> 卸载包列表
    loc_to_pkgs: BTreeMap<String, Vec<String>>,
    /// 无 ARP 外部解压包（如 `openjdk` 的 `lib\openjdk\*.zip.txt`）
    external_zip_installs: Vec<(PathBuf, Vec<String>)>,
}

impl ChocoLedger {
    fn match_arp_or_loc(&self, low_arp_key: &str, norm_loc: &str) -> Option<Vec<String>> {
        self.arp_key_to_pkgs
            .get(low_arp_key)
            .or_else(|| (!norm_loc.is_empty()).then(|| self.loc_to_pkgs.get(norm_loc)).flatten())
            .cloned()
    }
}

struct ActiveNuspec {
    id: String,
    deps: Vec<String>,
    has_arp_payload: bool,
}

fn load_chocolatey_ledger(home: &Path, env: Env) -> ChocoLedger {
    let designated_choco = env("ChocolateyInstall").filter(|p| p.is_absolute());
    let choco_root = designated_choco.clone().unwrap_or_else(|| PathBuf::from(r"C:\ProgramData\chocolatey"));
    if !choco_root.is_dir() || project(&choco_root, home).is_some() {
        return ChocoLedger::default();
    }
    // 默认路径必须经受保护目录 DACL 校验，防止普通用户在可写盘伪造 `chocolatey`。
    if designated_choco.is_none() && !installed(&choco_root) && !guarded(&choco_root) {
        return ChocoLedger::default();
    }

    // 1. 枚举 `lib\<id>\<id>.nuspec` 确认当前活跃已安装的包及其依赖关系。
    let lib_dir = choco_root.join("lib");
    let mut active: BTreeMap<String, ActiveNuspec> = BTreeMap::new();
    for entry in fs::read_dir(&lib_dir).into_iter().flatten().flatten() {
        let pkg_dir = entry.path();
        if !pkg_dir.is_dir() {
            continue;
        }
        let Some(folder_name) = pkg_dir.file_name().and_then(|n| n.to_str()) else { continue };
        let Some(nuspec_path) = find_nuspec_in_dir(&pkg_dir, folder_name) else { continue };
        let Some(xml) = sys::read_text(&nuspec_path) else { continue };
        let id = extract_xml_tag_value(&xml, "id").unwrap_or_else(|| folder_name.to_owned());
        let deps = extract_nuspec_dependencies(&xml);
        active.insert(id.to_ascii_lowercase(), ActiveNuspec { id, deps, has_arp_payload: false });
    }
    if active.is_empty() {
        return ChocoLedger::default();
    }

    // 2. 解析 `.chocolatey\<id>.<ver>\.registry` 明文 UTF-8 XML。
    let dot_choco = choco_root.join(".chocolatey");
    let mut raw_arp_hits: Vec<(String, String)> = Vec::new(); // (low_arp_key, low_pkg_id)
    let mut raw_loc_hits: Vec<(String, String)> = Vec::new(); // (norm_loc, low_pkg_id)

    let active_keys: Vec<String> = active.keys().cloned().collect();
    for entry in fs::read_dir(&dot_choco).into_iter().flatten().flatten() {
        let snap_dir = entry.path();
        let reg_xml_path = snap_dir.join(".registry");
        if !reg_xml_path.is_file() {
            continue;
        }
        let Some(dir_name) = snap_dir.file_name().and_then(|n| n.to_str()) else { continue };
        let Some(low_pkg_id) = match_dot_chocolatey_pkg(dir_name, &active_keys) else { continue };
        let Some(xml) = sys::read_text(&reg_xml_path) else { continue };

        for key_block in split_xml_blocks(&xml, "key") {
            let mut matched_any = false;
            if let Some(kp) = extract_xml_tag_value(key_block, "KeyPath") {
                let arp_sub = kp.trim().trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().unwrap_or_default();
                if !arp_sub.is_empty() {
                    raw_arp_hits.push((arp_sub.to_ascii_lowercase(), low_pkg_id.clone()));
                    matched_any = true;
                }
            }
            if let Some(loc_raw) = extract_xml_tag_value(key_block, "InstallLocation")
                && let Some(clean_loc) = clean_install_path(&loc_raw)
            {
                raw_loc_hits.push((norm_key(&clean_loc), low_pkg_id.clone()));
                matched_any = true;
            }
            if matched_any && let Some(item) = active.get_mut(&low_pkg_id) {
                item.has_arp_payload = true;
            }
        }
    }

    let mut ledger = ChocoLedger::default();
    for (low_arp, low_pkg) in raw_arp_hits {
        let pkgs = resolve_choco_uninstall_packages(&low_pkg, &active);
        ledger.arp_key_to_pkgs.insert(low_arp, pkgs);
    }
    for (norm_loc, low_pkg) in raw_loc_hits {
        let pkgs = resolve_choco_uninstall_packages(&low_pkg, &active);
        ledger.loc_to_pkgs.insert(norm_loc, pkgs);
    }

    // 3. 解析 `lib\<id>\*.txt`（如 `openjdk` 的 `*.zip.txt` 外部解压文件清单）。
    let norm_choco_root = norm_key(&choco_root);
    for (low_pkg, info) in &active {
        let pkg_dir = lib_dir.join(&info.id);
        for file in fs::read_dir(&pkg_dir).into_iter().flatten().flatten() {
            let p = file.path();
            let is_txt = p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("txt"));
            if !is_txt || !p.is_file() {
                continue;
            }
            let Some(text) = sys::read_text(&p) else { continue };
            for ext_root in extract_runtime_roots_from_zip_txt(&text, &norm_choco_root) {
                let norm_ext = norm_key(&ext_root);
                let pkgs = resolve_choco_uninstall_packages(low_pkg, &active);
                ledger.loc_to_pkgs.entry(norm_ext).or_insert_with(|| pkgs.clone());
                ledger.external_zip_installs.push((ext_root, pkgs));
            }
        }
    }

    ledger
}

fn find_nuspec_in_dir(pkg_dir: &Path, folder_name: &str) -> Option<PathBuf> {
    let exact = pkg_dir.join(format!("{folder_name}.nuspec"));
    if exact.is_file() {
        return Some(exact);
    }
    let want = format!("{}.nuspec", folder_name.to_ascii_lowercase());
    fs::read_dir(pkg_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.to_ascii_lowercase() == want) && p.is_file())
}

/// `.chocolatey\<pkgId>.<pkgVer>` 中 `<pkgId>` 本身可能含点号（如 `nodejs.install.22.14.0`），必须选最长匹配的活跃包 ID。
fn match_dot_chocolatey_pkg(dir_name: &str, active_low_ids: &[String]) -> Option<String> {
    let low = dir_name.to_ascii_lowercase();
    let mut best: Option<&String> = None;
    for id in active_low_ids {
        let valid = if low == *id {
            true
        } else if let Some(rest) = low.strip_prefix(id.as_str()).and_then(|r| r.strip_prefix('.')) {
            rest.chars().next().is_some_and(|c| c.is_ascii_digit())
        } else {
            false
        };
        if valid && best.is_none_or(|cur| id.len() > cur.len()) {
            best = Some(id);
        }
    }
    best.cloned()
}

/// 找出仅依赖实际载荷包 `payload_low_id` 的同族空元包（如 `python` -> `python3` -> `python312`，`nodejs` -> `nodejs.install`），
/// 并列排在载荷包前面输出 `choco uninstall python3 python312 -y`，绝不加 `-x`。
fn resolve_choco_uninstall_packages(payload_low_id: &str, active: &BTreeMap<String, ActiveNuspec>) -> Vec<String> {
    let Some(payload) = active.get(payload_low_id) else {
        return vec![payload_low_id.to_owned()];
    };
    let mut chain_low = vec![payload_low_id.to_owned()];
    // 最多向上追踪 3 层同族空元包（如 `python312` <- `python3` <- `python`）。
    for _ in 0..3 {
        let mut added = false;
        for (cand_low, cand) in active {
            if chain_low.contains(cand_low) || cand.has_arp_payload {
                continue;
            }
            // 空元包名必须是载荷包名的前缀（如 `python` / `python3` 之于 `python312`，`nodejs` 之于 `nodejs.install`），
            // 避免把仅依赖 `python3` 的无关第三方应用拉进来。
            let same_family = payload_low_id.starts_with(cand_low.as_str());
            let depends_on_chain = cand.deps.iter().any(|d| chain_low.contains(d));
            if same_family && depends_on_chain {
                chain_low.push(cand_low.clone());
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    // 外层空元包在前、实际载荷包在最后（并按包名长度升序使 `python` 在 `python3` 前）。
    let payload_name = payload.id.clone();
    let mut metas: Vec<String> = chain_low
        .into_iter()
        .filter(|k| k != payload_low_id)
        .filter_map(|k| active.get(&k).map(|a| a.id.clone()))
        .collect();
    metas.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    metas.push(payload_name);
    metas
}

fn extract_runtime_roots_from_zip_txt(text: &str, norm_choco_root: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for line in text.lines().take(4096) {
        let trimmed = line.trim().trim_matches('"');
        if trimmed.is_empty() {
            continue;
        }
        let p = Path::new(trimmed);
        if !p.is_absolute() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else { continue };
        let rt = match name.to_ascii_lowercase().as_str() {
            "node.exe" => Some(Runtime::Node),
            "python.exe" => Some(Runtime::Python),
            "java.exe" => Some(Runtime::Java),
            "go.exe" => Some(Runtime::Go),
            _ => None,
        };
        let Some(rt) = rt else { continue };
        let Some(root) = rt.root_from_exe(p) else { continue };
        let Some(clean_root) = clean_install_path(&root.display().to_string()) else { continue };
        let nk = norm_key(&clean_root);
        if !nk.starts_with(norm_choco_root) && !out.iter().any(|existing: &PathBuf| norm_key(existing) == nk) {
            out.push(clean_root);
        }
    }
    out
}

fn split_xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open_pat) {
        let after_open = &rest[start + open_pat.len()..];
        let valid_tag_boundary = after_open.starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/');
        if !valid_tag_boundary {
            rest = after_open;
            continue;
        }
        if let Some(rel_close) = rest[start..].find(&close_pat) {
            let end = start + rel_close + close_pat.len();
            out.push(&rest[start..end]);
            rest = &rest[end..];
        } else {
            break;
        }
    }
    out
}

fn extract_xml_tag_value(xml: &str, tag: &str) -> Option<String> {
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let mut search = xml;
    while let Some(pos) = search.find(&open_prefix) {
        let after = &search[pos + open_prefix.len()..];
        if !after.starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/') {
            search = after;
            continue;
        }
        let gt = after.find('>')?;
        // 自闭合空标签 `<InstallLocation />`
        if after[..gt].trim_end().ends_with('/') {
            return None;
        }
        let content_start = &after[gt + 1..];
        let end = content_start.find(&close_tag)?;
        let raw = content_start[..end].trim();
        let stripped = raw
            .strip_prefix("<![CDATA[")
            .and_then(|s| s.strip_suffix("]]>"))
            .map_or_else(|| unescape_xml(raw), str::to_owned);
        let trimmed = stripped.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    None
}

fn extract_nuspec_dependencies(xml: &str) -> Vec<String> {
    let mut deps = Vec::new();
    let mut rest = xml;
    while let Some(pos) = rest.find("<dependency") {
        let after = &rest[pos + "<dependency".len()..];
        let Some(end) = after.find('>') else { break };
        let attrs = &after[..end];
        if let Some(id) = extract_xml_attr(attrs, "id") {
            let low = id.to_ascii_lowercase();
            if !low.is_empty() && !deps.contains(&low) {
                deps.push(low);
            }
        }
        rest = &after[end + 1..];
    }
    deps
}

fn extract_xml_attr(attrs: &str, attr_name: &str) -> Option<String> {
    let mut rest = attrs;
    while let Some(eq) = rest.find('=') {
        let before = rest[..eq].trim_end();
        let key = before.rsplit(|c: char| c.is_ascii_whitespace()).next().unwrap_or(before);
        let after = rest[eq + 1..].trim_start();
        let quote = after.chars().next()?;
        if (quote == '"' || quote == '\'')
            && let Some(end_q) = after[1..].find(quote)
        {
            let val = &after[1..1 + end_q];
            if key.eq_ignore_ascii_case(attr_name) {
                return Some(unescape_xml(val).trim().to_owned());
            }
            rest = &after[1 + end_q + 1..];
            continue;
        }
        rest = &rest[eq + 1..];
    }
    None
}

fn unescape_xml(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&apos;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}
