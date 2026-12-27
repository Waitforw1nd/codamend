use super::*;

#[cfg(unix)]
fn place(on_path: bool) -> Place<'static> {
    Place {
        managed: Path::new("/home/u/.codamend/installs"),
        home: Path::new("/home/u"),
        on_path,
        grounds: &[],
        installers: &[],
    }
}
#[cfg(unix)]
fn at(rt: Runtime, v: &str, root: &str) -> Owner {
    let grounds = grounds(Path::new("/home/u"), &[], &[]);
    classify(rt, &Version::parse(rt, v).unwrap(), Path::new(root), Place { grounds: &grounds, ..place(false) })
}

#[test]
fn keeper_preserves_root_slash_on_unix_root_and_drive_prefixes() {
    let nix = Path::new("/nix/store/abc-nodejs-20.11.0");
    assert!(keeper(nix).is_some_and(|k| k.name == "Nix" && k.fits(nix)));
    for (raw, want_name) in [
        ("D:/nvm/v20.11.0", "nvm-windows"),
        ("C:/scoop/apps/nodejs/22.11.0", "Scoop"),
        ("D:/pyenv-win/versions/3.12.6", "pyenv-win"),
    ] {
        let p = Path::new(raw);
        assert!(keeper(p).is_some_and(|k| k.name == want_name && k.fits(p)), "{raw}");
    }
}

#[cfg(windows)]
#[test]
fn recognizes_windows_installers_managers_and_store_stubs_while_rejecting_repo_lookalikes() {
    use Runtime::*;
    let home = sys::real_path(&sys::temp_dir("win-owner"));
    let grounds_list = grounds(&home, &[], &[]);
    let installers = [
        InstallerEntry {
            install_location: PathBuf::from(r"C:\Program Files\nodejs"),
            display_name: "Node.js".into(),
            display_version: Some("22.11.0".into()),
            publisher: Some("Node.js Foundation".into()),
            key_name: "{11111111-2222-3333-4444-555555555555}".into(),
            uninstall_string: Some("MsiExec.exe /I{11111111-2222-3333-4444-555555555555}".into()),
            is_msi: true,
            is_machine_wide: true,
            managed_by: Some(WindowsPackageSource::OfficialInstaller),
        },
        InstallerEntry {
            install_location: PathBuf::from(r"C:\Program Files\Eclipse Adoptium\jdk-21.0.5.11-hotspot"),
            display_name: "Eclipse Temurin JDK".into(),
            display_version: Some("21.0.5".into()),
            publisher: Some("Eclipse Adoptium".into()),
            key_name: "{22222222-3333-4444-5555-666666666666}".into(),
            uninstall_string: None,
            is_msi: true,
            is_machine_wide: true,
            managed_by: Some(WindowsPackageSource::Winget {
                id: "EclipseAdoptium.Temurin.21.JDK".into(),
                product_code: Some("{22222222-3333-4444-5555-666666666666}".into()),
            }),
        },
        InstallerEntry {
            install_location: PathBuf::from(r"C:\Python312"),
            display_name: "Python 3.12.6 (64-bit)".into(),
            display_version: Some("3.12.6".into()),
            publisher: Some("Python Software Foundation".into()),
            key_name: "{33333333-4444-5555-6666-777777777777}".into(),
            uninstall_string: None,
            is_msi: false,
            is_machine_wide: true,
            managed_by: Some(WindowsPackageSource::Chocolatey { packages: vec!["python3".into(), "python312".into()] }),
        },
    ];
    let check = |rt: Runtime, v: &str, root: &Path| {
        let p = Place {
            managed: &home.join(".codamend/installs"),
            home: &home,
            on_path: false,
            grounds: &grounds_list,
            installers: &installers,
        };
        classify(rt, &Version::parse(rt, v).unwrap(), root, p)
    };

    // 1. Microsoft Store WindowsApps 占位程序绝不可采纳，但同目录下的 winget.exe 绝不能误判为占位程序
    let stub = home.join("AppData/Local/Microsoft/WindowsApps/python.exe");
    let winget_alias = home.join("AppData/Local/Microsoft/WindowsApps/winget.exe");
    assert!(is_store_stub(&stub));
    assert!(!is_store_stub(&winget_alias));
    let stub_owner = check(Python, "3.12.0", &stub);
    assert_eq!(stub_owner.kind, OwnerKind::Stub);
    assert!(!stub_owner.adoptable());

    // 2. 官方 MSI 安装包（静默无弹窗卸载）、winget 精确 product-code 卸载与 Chocolatey 载荷+元包卸载（不带 -x）
    let msi_node = check(Node, "22.11.0", Path::new(r"C:\Program Files\nodejs"));
    assert_eq!((msi_node.kind, msi_node.name.as_str()), (OwnerKind::System, "官方安装包"));
    assert_eq!(
        msi_node.remove.as_deref(),
        Some("msiexec.exe /x \"{11111111-2222-3333-4444-555555555555}\" /qn /norestart")
    );

    let winget_jdk = check(Java, "21.0.5", Path::new(r"C:\Program Files\Eclipse Adoptium\jdk-21.0.5.11-hotspot"));
    assert_eq!((winget_jdk.kind, winget_jdk.name.as_str()), (OwnerKind::Manager, "winget"));
    assert_eq!(
        winget_jdk.remove.as_deref(),
        Some(
            "winget uninstall --product-code \"{22222222-3333-4444-5555-666666666666}\" --exact --silent --disable-interactivity --accept-source-agreements"
        )
    );

    let choco_py = check(Python, "3.12.6", Path::new(r"C:\Python312"));
    assert_eq!((choco_py.kind, choco_py.name.as_str()), (OwnerKind::Manager, "Chocolatey"));
    assert_eq!(choco_py.remove.as_deref(), Some("choco uninstall python3 python312 -y"));

    // 3. Scoop、nvm-windows、pyenv-win、Python 安装管理器
    let scoop = check(Node, "22.11.0", &home.join("scoop/apps/nodejs-lts/22.11.0"));
    assert_eq!((scoop.name.as_str(), scoop.remove.as_deref()), ("Scoop", Some("scoop uninstall nodejs-lts")));

    let nvm_win = check(Node, "20.11.0", &home.join("AppData/Roaming/nvm/v20.11.0"));
    assert_eq!((nvm_win.name.as_str(), nvm_win.remove.as_deref()), ("nvm-windows", Some("nvm uninstall 20.11.0")));

    let pyenv_win = check(Python, "3.12.6", &home.join(".pyenv/pyenv-win/versions/3.12.6"));
    assert_eq!(
        (pyenv_win.name.as_str(), pyenv_win.remove.as_deref()),
        ("pyenv-win", Some("pyenv uninstall -f 3.12.6"))
    );

    let py_mgr = check(Python, "3.13.1", &home.join("AppData/Local/Python/pythoncore-3.13-64"));
    assert_eq!(
        (py_mgr.name.as_str(), py_mgr.remove.as_deref()),
        ("Python 安装管理器", Some("py uninstall --yes 3.13-64"))
    );

    // 4. 克隆仓库内部伪造的 scoop / nvm-windows 目录必须被 genuine 拦住！
    fs::create_dir_all(home.join("repo/.git")).unwrap();
    let fake_scoop = check(Node, "22.11.0", &home.join("repo/scoop/apps/nodejs/22.11.0"));
    assert_ne!(fake_scoop.kind, OwnerKind::Manager);
    let fake_nvm = check(Node, "20.11.0", &home.join("repo/nvm/v20.11.0"));
    assert_ne!(fake_nvm.kind, OwnerKind::Manager);

    // 5. Linux 根目录 `/nix/store/...` 与 Windows 盘符根目录 `D:\nvm\...`、`C:\scoop\...`、`D:\pyenv-win\...` 均不能丢根斜杠
    let nix = Path::new("/nix/store/abc-nodejs-20.11.0");
    assert!(keeper(nix).is_some_and(|k| k.name == "Nix" && k.fits(nix)));
    for (raw, want_name) in [
        (r"D:\nvm\v20.11.0", "nvm-windows"),
        (r"C:\scoop\apps\nodejs\22.11.0", "Scoop"),
        (r"D:\pyenv-win\versions\3.12.6", "pyenv-win"),
    ] {
        let p = Path::new(raw);
        assert!(keeper(p).is_some_and(|k| k.name == want_name && k.fits(p)), "{raw}");
    }

    // 6. grounds 去重且 home_of 在 Windows 下优先返回 Windows 默认目录
    let unique_len = grounds_list.iter().collect::<std::collections::BTreeSet<_>>().len();
    assert_eq!(grounds_list.len(), unique_len, "grounds 列表不应含重复目录");
    assert_eq!(home_of("fnm", &|_| None, &home), home.join("AppData/Roaming/fnm"));
    assert_eq!(home_of("volta", &|_| None, &home), home.join("AppData/Local/Volta"));
    assert_eq!(home_of("pyenv", &|_| None, &home), home.join(".pyenv/pyenv-win"));

    fs::remove_dir_all(home).unwrap();
}

/// 隔离测试注册表（`HKCU\Software\codamend-test\...`）写辅助与自动清理守卫，100% 不碰宿主机真实环境。
#[cfg(windows)]
mod win_test_helpers {
    use std::{ffi::c_void, fs, path::Path, ptr};

    use crate::win::registry::{RegHive, RegRoot};

    type Hkey = isize;
    const HKEY_CURRENT_USER: Hkey = 0x8000_0001u32 as i32 as isize;
    const KEY_WRITE: u32 = 0x0002_0006;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const REG_DWORD: u32 = 4;

    // 与 `win/registry.rs` 的 `win_tests` 保持 100% 相同 FFI 签名，杜绝合入后 `clashing_extern_declarations`。
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegCreateKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            reserved: u32,
            lp_class: *mut u16,
            dw_options: u32,
            sam_desired: u32,
            lp_security_attributes: *const u8,
            phk_result: *mut Hkey,
            lpdw_disposition: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            hkey: Hkey,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegDeleteTreeW(hkey: Hkey, lp_sub_key: *const u16) -> i32;
        fn RegDeleteKeyW(hkey: Hkey, lp_sub_key: *const u16) -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub struct TestRegSandbox {
        pub root: RegRoot,
        prefix: String,
    }

    impl TestRegSandbox {
        pub fn new(case_name: &str) -> Self {
            let prefix = format!(r"Software\codamend-test\dev-owner-{}-{case_name}", std::process::id());
            unsafe {
                let w = to_wide(&prefix);
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, w.as_ptr());
            }
            let root = RegRoot::redirected(&prefix).unwrap();
            Self { root, prefix }
        }

        fn set_str_typed(&self, hive: RegHive, subkey: &str, name: &str, val: &str, reg_type: u32) {
            let (_, real_sub) = self.root.resolve(hive, subkey).unwrap();
            let wsub = to_wide(&real_sub);
            let wname = to_wide(name);
            let wval = to_wide(val);
            unsafe {
                let mut hkey: Hkey = 0;
                assert_eq!(
                    RegCreateKeyExW(
                        HKEY_CURRENT_USER,
                        wsub.as_ptr(),
                        0,
                        ptr::null_mut(),
                        0,
                        KEY_WRITE,
                        ptr::null(),
                        &mut hkey,
                        ptr::null_mut(),
                    ),
                    0
                );
                let bytes = std::slice::from_raw_parts(wval.as_ptr().cast::<u8>(), wval.len() * 2);
                assert_eq!(RegSetValueExW(hkey, wname.as_ptr(), 0, reg_type, bytes.as_ptr(), bytes.len() as u32), 0);
                RegCloseKey(hkey);
            }
        }

        pub fn set_sz(&self, hive: RegHive, subkey: &str, name: &str, val: &str) {
            self.set_str_typed(hive, subkey, name, val, REG_SZ);
        }

        pub fn set_expand_sz(&self, hive: RegHive, subkey: &str, name: &str, val: &str) {
            self.set_str_typed(hive, subkey, name, val, REG_EXPAND_SZ);
        }

        pub fn set_dword(&self, hive: RegHive, subkey: &str, name: &str, val: u32) {
            let (_, real_sub) = self.root.resolve(hive, subkey).unwrap();
            let wsub = to_wide(&real_sub);
            let wname = to_wide(name);
            let bytes = val.to_le_bytes();
            unsafe {
                let mut hkey: Hkey = 0;
                assert_eq!(
                    RegCreateKeyExW(
                        HKEY_CURRENT_USER,
                        wsub.as_ptr(),
                        0,
                        ptr::null_mut(),
                        0,
                        KEY_WRITE,
                        ptr::null(),
                        &mut hkey,
                        ptr::null_mut(),
                    ),
                    0
                );
                assert_eq!(RegSetValueExW(hkey, wname.as_ptr(), 0, REG_DWORD, bytes.as_ptr(), 4), 0);
                RegCloseKey(hkey);
            }
        }
    }

    impl Drop for TestRegSandbox {
        fn drop(&mut self) {
            unsafe {
                let w = to_wide(&self.prefix);
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, w.as_ptr());
                let parent = to_wide(r"Software\codamend-test");
                let _ = RegDeleteKeyW(HKEY_CURRENT_USER, parent.as_ptr());
            }
        }
    }

    /// 用系统 `System32\winsqlite3.dll` 在 `%TEMP%` 测试目录内生成真实 SQLite 3 `installed.db`。
    pub fn write_test_winget_sqlite_db(db_path: &Path, sql: &str) {
        const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
        const SQLITE_OPEN_READWRITE: i32 = 0x0000_0002;
        const SQLITE_OPEN_CREATE: i32 = 0x0000_0004;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn LoadLibraryExW(lpLibFileName: *const u16, hFile: *mut c_void, dwFlags: u32) -> *mut c_void;
            fn GetProcAddress(hModule: *mut c_void, lpProcName: *const u8) -> *mut c_void;
        }

        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let mut c_path = db_path.to_str().unwrap().as_bytes().to_vec();
        c_path.push(0);
        let mut c_sql = sql.as_bytes().to_vec();
        c_sql.push(0);

        unsafe {
            let wdll = to_wide("winsqlite3.dll");
            let hmod = LoadLibraryExW(wdll.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
            assert!(!hmod.is_null(), "System32\\winsqlite3.dll 应当可用");
            type OpenFn = unsafe extern "system" fn(*const u8, *mut *mut c_void, i32, *const u8) -> i32;
            type ExecFn =
                unsafe extern "system" fn(*mut c_void, *const u8, *const c_void, *mut c_void, *mut *mut u8) -> i32;
            type CloseFn = unsafe extern "system" fn(*mut c_void) -> i32;

            let open_v2 = std::mem::transmute::<*mut c_void, OpenFn>(GetProcAddress(
                hmod,
                c"sqlite3_open_v2".as_ptr().cast::<u8>(),
            ));
            let exec =
                std::mem::transmute::<*mut c_void, ExecFn>(GetProcAddress(hmod, c"sqlite3_exec".as_ptr().cast::<u8>()));
            let close = std::mem::transmute::<*mut c_void, CloseFn>(GetProcAddress(
                hmod,
                c"sqlite3_close".as_ptr().cast::<u8>(),
            ));

            let mut db: *mut c_void = ptr::null_mut();
            assert_eq!(open_v2(c_path.as_ptr(), &mut db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, ptr::null()), 0);
            assert_eq!(exec(db, c_sql.as_ptr(), ptr::null(), ptr::null_mut(), ptr::null_mut()), 0);
            assert_eq!(close(db), 0);
        }
    }

    /// 在 `%TEMP%` 测试目录内创建 NTFS 目录联接（无需管理员权限或开发者模式）。
    pub fn make_test_junction(link: &Path, target: &Path) {
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        let link_win = link.display().to_string().replace('/', r"\");
        let target_win = target.display().to_string().replace('/', r"\");
        let out = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J", &link_win, &target_win])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "mklink /J 应当在普通权限下成功: {link_win} -> {target_win}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// 先摘除树内所有重解析点（Junction）再删除目录树，避免文件系统过滤驱动下并发删联接与目标报 `ERROR_DIR_NOT_EMPTY (145)`。
    pub fn cleanup_test_tree(root: &Path) {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

        fn unlink_junctions(dir: &Path) {
            let Ok(entries) = fs::read_dir(dir) else { return };
            for entry in entries.flatten() {
                let p = entry.path();
                let Ok(meta) = fs::symlink_metadata(&p) else { continue };
                if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    let _ = fs::remove_dir(&p);
                } else if meta.is_dir() {
                    unlink_junctions(&p);
                }
            }
        }

        unlink_junctions(root);
        for attempt in 0..4 {
            match fs::remove_dir_all(root) {
                Ok(()) => return,
                Err(_) if !root.exists() => return,
                Err(_) if attempt < 3 => std::thread::sleep(std::time::Duration::from_millis(25)),
                Err(e) => panic!("清理测试目录失败 {}: {e}", root.display()),
            }
        }
    }
}

#[cfg(windows)]
#[test]
fn discovers_arp_msi_burn_pymanager_winget_sqlite_and_chocolatey_without_touching_user_dirs() {
    use crate::win::registry::RegHive::{Hkcu, Hklm};
    use Runtime::*;
    use win_test_helpers::{TestRegSandbox, write_test_winget_sqlite_db};

    let sandbox = TestRegSandbox::new("installers");
    let home = sys::real_path(&sys::temp_dir("win-reg-owner"));
    let local_app = home.join("AppData/Local");
    let choco_root = home.join("choco-install");

    let uninst_64 = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
    let uninst_32 = r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall";

    // 1. Node.js 官方 `.msi`：`InstallLocation` 为空，靠 `HKLM\Software\Node.js` + `Version == DisplayVersion` 关联，且 `MsiExec.exe /I` 转为 `/x ... /qn /norestart`
    let node_guid = "{EA4A8E4A-F5BF-454F-B107-666BE3F30608}";
    sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{node_guid}"), "DisplayName", "Node.js");
    sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{node_guid}"), "DisplayVersion", "22.14.0");
    sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{node_guid}"), "InstallLocation", "");
    sandbox.set_sz(
        Hklm,
        &format!(r"{uninst_64}\{node_guid}"),
        "UninstallString",
        &format!("MsiExec.exe /I{node_guid}"),
    );
    sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{node_guid}"), "WindowsInstaller", 1);
    sandbox.set_sz(Hklm, r"Software\Node.js", "InstallPath", r"C:\Program Files\nodejs\");
    sandbox.set_sz(Hklm, r"Software\Node.js", "Version", "22.14.0");

    // 2. Python 传统 32 位 Burn `.exe`：① 用户级在 `HKCU`（被 winget `installed.db` 接管）；② 机器级在 `HKLM\Software\WOW6432Node`（手动双击装的官方包）；
    //    同时写入 `SystemComponent == 1` 的子 MSI 项，验证子 MSI 必被跳过！
    let py_user_guid = "{B6CE88EB-2CE3-4D91-8EFC-425AE1F48CAF}";
    let py_user_dir = home.join(r"AppData\Local\Programs\Python\Python312");
    fs::create_dir_all(&py_user_dir).unwrap();
    sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\{py_user_guid}"), "DisplayName", "Python 3.12.10 (64-bit)");
    sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\{py_user_guid}"), "DisplayVersion", "3.12.10150.0");
    sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\{py_user_guid}"), "Publisher", "Python Software Foundation");
    sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\{py_user_guid}"), "BundleProviderKey", "CPython-3.12");
    sandbox.set_sz(
        Hkcu,
        &format!(r"{uninst_64}\{py_user_guid}"),
        "QuietUninstallString",
        r#""C:\Package Cache\python-3.12.10-amd64.exe" /uninstall /quiet"#,
    );
    sandbox.set_sz(Hkcu, r"Software\Python\PythonCore\3.12", "Version", "3.12.10");
    sandbox.set_sz(Hkcu, r"Software\Python\PythonCore\3.12\InstallPath", "", &py_user_dir.display().to_string());

    // 子 MSI 组件（`SystemComponent == 1`，若不过滤会误匹配或拆坏 Python！）
    let sub_msi_guid = "{9D09C9EF-A57C-422A-B79A-CC922079653A}";
    sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{sub_msi_guid}"), "DisplayName", "Python 3.12.10 Core Interpreter");
    sandbox.set_sz(
        Hklm,
        &format!(r"{uninst_64}\{sub_msi_guid}"),
        "InstallLocation",
        &py_user_dir.display().to_string(),
    );
    sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{sub_msi_guid}"), "SystemComponent", 1);
    sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{sub_msi_guid}"), "WindowsInstaller", 1);

    // 机器级手动安装的 Python 3.11（32 位 Burn 落在 `WOW6432Node`，不在 winget `installed.db` 中）
    let py_mach_guid = "{A1B2C3D4-1111-2222-3333-444455556666}";
    sandbox.set_sz(Hklm, &format!(r"{uninst_32}\{py_mach_guid}"), "DisplayName", "Python 3.11.9 (64-bit)");
    sandbox.set_sz(Hklm, &format!(r"{uninst_32}\{py_mach_guid}"), "DisplayVersion", "3.11.9150.0");
    sandbox.set_sz(Hklm, &format!(r"{uninst_32}\{py_mach_guid}"), "Publisher", "Python Software Foundation");
    sandbox.set_sz(Hklm, &format!(r"{uninst_32}\{py_mach_guid}"), "BundleProviderKey", "CPython-3.11");
    sandbox.set_sz(
        Hklm,
        &format!(r"{uninst_32}\{py_mach_guid}"),
        "QuietUninstallString",
        r#""C:\ProgramData\Package Cache\python-3.11.9-amd64.exe" /uninstall /quiet"#,
    );
    sandbox.set_sz(Hklm, r"Software\Python\PythonCore\3.11\InstallPath", "", r"C:\Program Files\Python311\");

    // 3. `uv` 与 `pyenv-win -r` 也写了 `Software\Python`，但必须优先归属版本管理器，绝不能误归官方安装包！
    let uv_py_dir = home.join(r"AppData\Roaming\uv\python\cpython-3.12.14-windows-x86_64-none");
    let pyenv_py_dir = home.join(r".pyenv\pyenv-win\versions\3.10.11");
    fs::create_dir_all(&uv_py_dir).unwrap();
    fs::create_dir_all(&pyenv_py_dir).unwrap();
    sandbox.set_sz(Hkcu, r"Software\Python\Astral\CPython3.12.14\InstallPath", "", &uv_py_dir.display().to_string());
    sandbox.set_sz(Hkcu, r"Software\Python\PythonCore\3.10\InstallPath", "", &pyenv_py_dir.display().to_string());

    // 4. 新版 `pymanager`：`HKCU\...\Uninstall\pymanager-<id>` + `ManagedByPyManager == 1`
    let pymgr_dir = home.join(r"AppData\Local\Python\pythoncore-3.14-64");
    fs::create_dir_all(&pymgr_dir).unwrap();
    sandbox.set_sz(
        Hkcu,
        &format!(r"{uninst_64}\pymanager-pythoncore-3.14-64"),
        "InstallLocation",
        &pymgr_dir.display().to_string(),
    );
    sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\pymanager-pythoncore-3.14-64"), "DisplayVersion", "3.14");
    sandbox.set_dword(Hkcu, &format!(r"{uninst_64}\pymanager-pythoncore-3.14-64"), "ManagedByPyManager", 1);
    sandbox.set_sz(
        Hkcu,
        &format!(r"{uninst_64}\pymanager-pythoncore-3.14-64"),
        "UninstallString",
        r#""C:\Program Files\PyManager\pymanager.exe" uninstall --yes --by-id "pythoncore-3.14-64""#,
    );

    // 5. Go 官方 `.msi`（测 `HKCU\Software\GoProgrammingLanguage\installLocation` 回退）与 Temurin `.msi`
    let go_guid = "{BBD247E5-0906-474C-9D90-E1B6C5874D58}";
    sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{go_guid}"), "DisplayName", "Go Programming Language amd64 go1.24.1");
    sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{go_guid}"), "WindowsInstaller", 1);
    sandbox.set_sz(Hkcu, r"Software\GoProgrammingLanguage", "installLocation", r"C:\Program Files\Go\");

    let temurin_guid = "{EDA66F05-1E77-48BF-96D1-D74358434223}";
    sandbox.set_sz(
        Hklm,
        &format!(r"{uninst_64}\{temurin_guid}"),
        "DisplayName",
        "Eclipse Temurin JDK with Hotspot 21.0.13.1+2 (x64)",
    );
    sandbox.set_sz(
        Hklm,
        &format!(r"{uninst_64}\{temurin_guid}"),
        "InstallLocation",
        r"C:\Program Files\Eclipse Adoptium\jdk-21.0.13-hotspot\",
    );
    sandbox.set_sz(
        Hklm,
        &format!(r"{uninst_64}\{temurin_guid}"),
        "UninstallString",
        &format!("MsiExec.exe /I{temurin_guid}"),
    );
    sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{temurin_guid}"), "WindowsInstaller", 1);

    // 6. Chocolatey：① 调 MSI/Burn 的 `python312`（连同两层空元包 `python` -> `python3` -> `python312`，且无关应用 `yt-dlp` 依赖 `python3` 绝不能被误带入，绝不加 `-x`）；
    //                ② 无 ARP 的外部解压包 `openjdk`（`lib\openjdk\openjdk.zip.txt`）。
    let choco_py_guid = "{77777777-8888-9999-AAAA-BBBBBBBBBBBB}";
    sandbox.set_sz(Hklm, &format!(r"{uninst_32}\{choco_py_guid}"), "DisplayName", "Python 3.12.6 (64-bit)");
    sandbox.set_sz(Hklm, &format!(r"{uninst_32}\{choco_py_guid}"), "InstallLocation", r"C:\Python312\");
    for (pkg, nuspec) in [
        (
            "python312",
            r#"<?xml version="1.0"?><package><metadata><id>python312</id><dependencies><dependency id="vcredist2015" /></dependencies></metadata></package>"#,
        ),
        (
            "python3",
            r#"<?xml version="1.0"?><package><metadata><id>python3</id><dependencies><dependency id="python312" version="[3.12.6]" /></dependencies></metadata></package>"#,
        ),
        (
            "python",
            r#"<?xml version="1.0"?><package><metadata><id>python</id><dependencies><dependency id="python3" version="[3.12.6]" /></dependencies></metadata></package>"#,
        ),
        (
            "yt-dlp",
            r#"<?xml version="1.0"?><package><metadata><id>yt-dlp</id><dependencies><dependency id="python3" /></dependencies></metadata></package>"#,
        ),
        ("openjdk", r#"<?xml version="1.0"?><package><metadata><id>openjdk</id></metadata></package>"#),
    ] {
        let dir = choco_root.join("lib").join(pkg);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{pkg}.nuspec")), nuspec).unwrap();
    }
    let dot_reg_dir = choco_root.join(r".chocolatey\python312.3.12.6");
    fs::create_dir_all(&dot_reg_dir).unwrap();
    fs::write(
        dot_reg_dir.join(".registry"),
        format!(
            "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?>\
            <registrySnapshot><keys><key installerType=\"Custom\" displayName=\"Python 3.12.6\">\
            <KeyPath>HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{choco_py_guid}</KeyPath>\
            <InstallLocation><![CDATA[C:\\Python312\\]]></InstallLocation>\
            </key></keys></registrySnapshot>"
        ),
    )
    .unwrap();
    fs::write(
        choco_root.join(r"lib\openjdk\openjdk-27.0.1_windows-x64_bin.zip.txt"),
        "C:\\Program Files\\OpenJDK\\jdk-27.0.1\\release\r\nC:\\Program Files\\OpenJDK\\jdk-27.0.1\\bin\\java.exe\r\n",
    )
    .unwrap();

    // 7. Winget `installed.db`（把 `py_user_guid` 小写写入 `productcodes`，并检验读取后用户目录下零 `-shm`/`-wal` 生成！）
    let winget_state_dir = local_app
        .join(r"Packages\Microsoft.DesktopAppInstaller_8wekyb3d8bbwe\LocalState\Microsoft.Winget.Source_8wekyb3d8bbwe");
    let winget_db_path = winget_state_dir.join("installed.db");
    write_test_winget_sqlite_db(
        &winget_db_path,
        &format!(
            "CREATE TABLE ids (rowid INTEGER PRIMARY KEY, id TEXT); \
             CREATE TABLE versions (rowid INTEGER PRIMARY KEY, version TEXT); \
             CREATE TABLE manifest (rowid INTEGER PRIMARY KEY, id INT64, version INT64); \
             CREATE TABLE productcodes (rowid INTEGER PRIMARY KEY, productcode TEXT); \
             CREATE TABLE productcodes_map (manifest INT64, productcode INT64); \
             INSERT INTO ids VALUES (1, 'Python.Python.3.12'); \
             INSERT INTO versions VALUES (1, '3.12.10'); \
             INSERT INTO manifest VALUES (1, 1, 1); \
             INSERT INTO productcodes VALUES (1, '{}'); \
             INSERT INTO productcodes_map VALUES (1, 1);",
            py_user_guid.to_ascii_lowercase()
        ),
    );
    let before_bytes = fs::read(&winget_db_path).unwrap();

    let env_fn = |name: &str| match name {
        "LOCALAPPDATA" => Some(local_app.clone()),
        "ChocolateyInstall" => Some(choco_root.clone()),
        _ => None,
    };
    let discovered = discover_installers(&sandbox.root, &home, &env_fn);
    let reused = installers::for_lookup(&discovered, &home);
    assert!(!discovered.is_empty() && std::ptr::eq(reused.as_ref(), discovered.as_slice()), "已有的安装记录应直接借用");

    // 铁证：用户 `LocalState\...` 目录下只存在原始 `installed.db`，0 个 `-wal`/`-shm`/`-journal`，字节分毫不差！
    let state_files: Vec<String> = fs::read_dir(&winget_state_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(state_files, vec!["installed.db"], "读取 installed.db 绝不能产生 -wal/-shm 文件");
    assert_eq!(fs::read(&winget_db_path).unwrap(), before_bytes);

    let grounds_list = grounds(&home, &[], &[]);
    let classify_at = |rt: Runtime, ver: &str, dir: &Path| {
        let p = Place {
            managed: &home.join(".codamend/installs"),
            home: &home,
            on_path: false,
            grounds: &grounds_list,
            installers: &discovered,
        };
        let owner = classify(rt, &Version::parse(rt, ver).unwrap(), dir, p);
        let inst = Install {
            runtime: rt,
            version: Version::parse(rt, ver).unwrap(),
            exe: dir.join(rt.exe_name()),
            root: dir.to_owned(),
            arch: None,
            flavor: None,
            owner: owner.clone(),
            health: crate::model::Health::Unverified,
            size: None,
            mtime: 0,
        };
        (owner, uninstaller(&inst, &home))
    };

    // 验证 Node `.msi`
    let (o_node, u_node) = classify_at(Node, "22.14.0", Path::new(r"C:\Program Files\nodejs"));
    assert_eq!((o_node.kind, o_node.name.as_str()), (OwnerKind::System, "官方安装包"));
    assert_eq!(u_node.as_deref(), Some(&*format!("msiexec.exe /x \"{node_guid}\" /qn /norestart")));

    // 验证 winget 装的 Python Burn `.exe`（未被 `SystemComponent == 1` 子 MSI 干扰，精确走 `winget uninstall --product-code`）
    let (o_py_wg, u_py_wg) = classify_at(Python, "3.12.10", &py_user_dir);
    assert_eq!((o_py_wg.kind, o_py_wg.name.as_str()), (OwnerKind::Manager, "winget"));
    assert_eq!(
        u_py_wg.as_deref(),
        Some(&*format!(
            "winget uninstall --product-code \"{py_user_guid}\" --exact --silent --disable-interactivity --accept-source-agreements"
        ))
    );

    // 验证手动装的机器级 Python Burn `.exe`（`WOW6432Node`，不在 `installed.db`，保留 `QuietUninstallString`）
    let (o_py_manual, u_py_manual) = classify_at(Python, "3.11.9", Path::new(r"C:\Program Files\Python311"));
    assert_eq!((o_py_manual.kind, o_py_manual.name.as_str()), (OwnerKind::System, "官方安装包"));
    assert_eq!(
        u_py_manual.as_deref(),
        Some(r#""C:\ProgramData\Package Cache\python-3.11.9-amd64.exe" /uninstall /quiet"#)
    );

    // 验证归属优先级：即使 `uv` 和 `pyenv-win -r` 写了 PEP 514 `Software\Python`，仍然优先认作各自版本管理器！
    let (o_uv, u_uv) = classify_at(Python, "3.12.14", &uv_py_dir);
    assert_eq!((o_uv.kind, o_uv.name.as_str()), (OwnerKind::Manager, "uv"));
    assert_eq!(u_uv.as_deref(), Some("uv python uninstall cpython-3.12.14-windows-x86_64-none"));

    let (o_pyenv, u_pyenv) = classify_at(Python, "3.10.11", &pyenv_py_dir);
    assert_eq!((o_pyenv.kind, o_pyenv.name.as_str()), (OwnerKind::Manager, "pyenv-win"));
    assert_eq!(u_pyenv.as_deref(), Some("pyenv uninstall -f 3.10.11"));

    // 验证新版 `pymanager` 保留其 `--yes --by-id` 静默卸载命令
    let (o_pymgr, u_pymgr) = classify_at(Python, "3.14.0", &pymgr_dir);
    assert_eq!((o_pymgr.kind, o_pymgr.name.as_str()), (OwnerKind::Manager, "Python 安装管理器"));
    assert_eq!(
        u_pymgr.as_deref(),
        Some(r#""C:\Program Files\PyManager\pymanager.exe" uninstall --yes --by-id "pythoncore-3.14-64""#)
    );

    // 验证 Go `.msi` 与 Temurin `.msi` 静默卸载
    let (o_go, u_go) = classify_at(Go, "1.24.1", Path::new(r"C:\Program Files\Go"));
    assert_eq!(o_go.name, "官方安装包");
    assert_eq!(u_go.as_deref(), Some(&*format!("msiexec.exe /x \"{go_guid}\" /qn /norestart")));

    let (o_tem, u_tem) =
        classify_at(Java, "21.0.13", Path::new(r"C:\Program Files\Eclipse Adoptium\jdk-21.0.13-hotspot"));
    assert_eq!(o_tem.name, "官方安装包");
    assert_eq!(u_tem.as_deref(), Some(&*format!("msiexec.exe /x \"{temurin_guid}\" /qn /norestart")));

    // 验证 Chocolatey `.registry` XML（并列带上 `python`、`python3` 两层同族空元包，不含 `yt-dlp`，且严禁 `-x`！）
    let (o_choco, u_choco) = classify_at(Python, "3.12.6", Path::new(r"C:\Python312"));
    assert_eq!((o_choco.kind, o_choco.name.as_str()), (OwnerKind::Manager, "Chocolatey"));
    assert_eq!(u_choco.as_deref(), Some("choco uninstall python python3 python312 -y"));
    assert!(!u_choco.as_deref().unwrap().contains("-x"));

    // 验证 Chocolatey 无 ARP 外部解压包 `openjdk`（`*.zip.txt`）
    let (o_choco_jdk, u_choco_jdk) = classify_at(Java, "27.0.1", Path::new(r"C:\Program Files\OpenJDK\jdk-27.0.1"));
    assert_eq!((o_choco_jdk.kind, o_choco_jdk.name.as_str()), (OwnerKind::Manager, "Chocolatey"));
    assert_eq!(u_choco_jdk.as_deref(), Some("choco uninstall openjdk -y"));

    fs::remove_dir_all(home).unwrap();
}

#[cfg(windows)]
#[test]
fn covers_all_11_windows_managers_relocated_junctions_multi_version_scoop_and_forged_repos() {
    use Runtime::*;
    use win_test_helpers::{cleanup_test_tree, make_test_junction};

    let base = sys::real_path(&sys::temp_dir("win-11-mgrs"));
    let home = base.join("user-home");
    let moved_disk = base.join("big-d-drive");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&moved_disk).unwrap();

    // 1. Scoop：① 通过 `~/.config/scoop/config.json` 搬家到 `big-d-drive\my-scoop`；
    //           ② `behind` 同时认 `shims` 与 `apps\<pkg>\current` Junction；
    //           ③ 单版本包给 `scoop uninstall`，多版本并存包（`20.11.0` + `22.11.0` + `current`）返回 `None`！
    let custom_scoop = moved_disk.join("my-scoop");
    fs::create_dir_all(custom_scoop.join("apps/scoop/current")).unwrap();
    fs::create_dir_all(custom_scoop.join("shims")).unwrap();
    fs::create_dir_all(custom_scoop.join("apps/go/1.24.1/bin")).unwrap();
    make_test_junction(&custom_scoop.join("apps/go/current"), &custom_scoop.join("apps/go/1.24.1"));
    fs::create_dir_all(custom_scoop.join("apps/nodejs/20.11.0")).unwrap();
    fs::create_dir_all(custom_scoop.join("apps/nodejs/22.11.0")).unwrap();
    make_test_junction(&custom_scoop.join("apps/nodejs/current"), &custom_scoop.join("apps/nodejs/22.11.0"));
    fs::create_dir_all(home.join(".config/scoop")).unwrap();
    fs::write(
        home.join(".config/scoop/config.json"),
        serde_json::json!({ "root_path": custom_scoop.display().to_string() }).to_string(),
    )
    .unwrap();

    assert!(behind(&[custom_scoop.join("shims")]).contains(&custom_scoop), "behind 必须认 Scoop shims");
    assert!(
        behind(&[custom_scoop.join("apps/go/current/bin")]).contains(&custom_scoop),
        "behind 必须认 Scoop current 联接"
    );

    // 2. `nvm-windows`：`%LocalAppData%\nvm\settings.txt` 中的 `root:` 指向 `big-d-drive\nvm-versions`
    let custom_nvm_versions = moved_disk.join("nvm-versions");
    fs::create_dir_all(custom_nvm_versions.join("v20.18.0")).unwrap();
    fs::create_dir_all(home.join("AppData/Local/nvm")).unwrap();
    fs::write(
        home.join("AppData/Local/nvm/settings.txt"),
        format!("root: {}\r\npath: C:\\nvm4w\\nodejs\r\n", custom_nvm_versions.display()),
    )
    .unwrap();

    // 3. `fnm`：原位 `%AppData%\fnm` 是指向 `big-d-drive\fnm-data` 的目录联接（Junction）！
    let moved_fnm = moved_disk.join("fnm-data");
    fs::create_dir_all(moved_fnm.join("aliases")).unwrap();
    fs::create_dir_all(moved_fnm.join("node-versions/v22.12.0/installation")).unwrap();
    make_test_junction(&home.join("AppData/Roaming/fnm"), &moved_fnm);

    // 4. `pyenv-win`：克隆在 `~/.pyenv/.git`，且 `versions` 子目录单独用 Junction 挪到了 `big-d-drive\all-pythons`！
    let moved_pythons = moved_disk.join("all-pythons");
    fs::create_dir_all(moved_pythons.join("3.12.8")).unwrap();
    fs::create_dir_all(home.join(".pyenv/.git")).unwrap();
    fs::create_dir_all(home.join(".pyenv/pyenv-win/libexec")).unwrap();
    fs::create_dir_all(home.join(".pyenv/pyenv-win/bin")).unwrap();
    fs::write(home.join(".pyenv/pyenv-win/libexec/pyenv.vbs"), "").unwrap();
    fs::write(home.join(".pyenv/pyenv-win/bin/pyenv.bat"), "").unwrap();
    make_test_junction(&home.join(".pyenv/pyenv-win/versions"), &moved_pythons);
    assert!(!stray(&home.join(".pyenv/pyenv-win/versions/3.12.8"), &home), "克隆在 ~/.pyenv 的真 pyenv-win 不算 stray");

    // 5. `uv`：`.local\bin\python3.12.exe` 模拟 47KB `uv.Trampoline` 内嵌 UTF-8 `UV_PYTHON_PATH`，由 `behind` 反推搬家后的 `uv` 目录！
    let moved_uv = moved_disk.join("moved-uv");
    let uv_py_exe = moved_uv.join(r"python\cpython-3.12.14-windows-x86_64-none\python.exe");
    fs::create_dir_all(uv_py_exe.parent().unwrap()).unwrap();
    fs::write(&uv_py_exe, b"MZ").unwrap();
    fs::write(moved_uv.join(r"python\.lock"), "").unwrap();
    let local_bin = home.join(".local/bin");
    fs::create_dir_all(&local_bin).unwrap();
    let mut trampoline = b"MZ-mock-uv.Trampoline\0U\0V\0_\0P\0Y\0T\0H\0O\0N\0_\0P\0A\0T\0H\0".to_vec();
    trampoline.extend_from_slice(uv_py_exe.display().to_string().as_bytes());
    trampoline.push(0);
    fs::write(local_bin.join("python3.12.exe"), &trampoline).unwrap();
    let uv_behind = behind(std::slice::from_ref(&local_bin));
    assert!(uv_behind.contains(&moved_uv), "behind 必须能从 uv.Trampoline 的 UV_PYTHON_PATH 反推搬家后的 uv 根目录");

    // 6. `mise` 实验态：`installs\java\temurin-21.0.6+7.0.LTS` Junction 指向 `i\java-temurin-21-a1b2c3`
    let mise_root = home.join("AppData/Local/mise");
    let mise_store = mise_root.join("i/java-temurin-21-a1b2c3");
    fs::create_dir_all(mise_store.join("bin")).unwrap();
    fs::create_dir_all(mise_root.join("installs/java")).unwrap();
    make_test_junction(&mise_root.join("installs/java/temurin-21.0.6+7.0.LTS"), &mise_store);
    make_test_junction(&mise_root.join("installs/java/latest"), &mise_store);

    // 7. `conda`：验证 `environments.txt` 带 BOM 的 Windows 绝对路径 + 全部 5 种 Windows `# cmd:` 形态！
    type CondaCmdFmt = fn(&Path) -> String;
    let conda_bases: [(&str, CondaCmdFmt); 5] = [
        ("c-script", |b| format!("# cmd: {}\\Scripts\\conda-script.py create -n e1\r\n", b.display())),
        ("c-pip", |b| format!("# cmd: {}\\Scripts\\conda create -n e2\r\n", b.display())),
        ("c-mamba", |b| format!("# cmd: \"{}\\Library\\bin\\mamba.exe\" create -n e3\r\n", b.display())),
        ("c-standalone", |b| format!("# cmd: {}\\_conda.exe create -n e4\r\n", b.display())),
        ("c-ctor", |_| "# cmd: constructor --platform win-64\r\n".to_owned()),
    ];
    let mut env_lines = String::from("\u{feff}");
    for (i, (bname, fmt_cmd)) in conda_bases.iter().enumerate() {
        let bdir = moved_disk.join(bname);
        fs::create_dir_all(bdir.join("conda-meta")).unwrap();
        fs::create_dir_all(bdir.join("condabin")).unwrap();
        if *bname == "c-ctor" {
            fs::write(bdir.join("conda-meta/history"), fmt_cmd(&bdir)).unwrap();
            env_lines.push_str(&format!("{}\r\n", bdir.display()));
        } else {
            let edir = moved_disk.join(format!("conda-env-{i}"));
            fs::create_dir_all(edir.join("conda-meta")).unwrap();
            fs::write(edir.join("conda-meta/history"), fmt_cmd(&bdir)).unwrap();
            env_lines.push_str(&format!("{}\r\n", edir.display()));
        }
    }
    fs::create_dir_all(home.join(".conda")).unwrap();
    fs::write(home.join(".conda/environments.txt"), env_lines).unwrap();

    let grounds_list = grounds(&home, &[], &uv_behind);
    for (bname, _) in &conda_bases {
        assert!(
            grounds_list.contains(&moved_disk.join(bname)),
            "conda base `{bname}` 应当通过 environments.txt + history 识别进 grounds"
        );
    }

    let eval = |rt: Runtime, ver: &str, root: &Path| {
        let p = Place {
            managed: &home.join(".codamend/installs"),
            home: &home,
            on_path: false,
            grounds: &grounds_list,
            installers: &[],
        };
        let owner = classify(rt, &Version::parse(rt, ver).unwrap(), root, p);
        let inst = Install {
            runtime: rt,
            version: Version::parse(rt, ver).unwrap(),
            exe: root.join(rt.exe_name()),
            root: root.to_owned(),
            arch: None,
            flavor: None,
            owner: owner.clone(),
            health: crate::model::Health::Unverified,
            size: None,
            mtime: 0,
        };
        (owner, uninstaller(&inst, &home))
    };

    // Scoop 单版本 vs 多版本禁卸
    let (o_scoop_go, u_scoop_go) = eval(Go, "1.24.1", &custom_scoop.join("apps/go/1.24.1"));
    assert_eq!((o_scoop_go.name.as_str(), u_scoop_go.as_deref()), ("Scoop", Some("scoop uninstall go")));

    let (o_scoop_multi, u_scoop_multi) = eval(Node, "20.11.0", &custom_scoop.join("apps/nodejs/20.11.0"));
    assert_eq!(o_scoop_multi.name, "Scoop");
    assert_eq!(o_scoop_multi.remove, None, "Scoop 多版本并存时绝不能建议 scoop uninstall");
    assert_eq!(u_scoop_multi, None);

    // nvm-windows `settings.txt` `root:` 搬家识别
    // 同时让 `keeper` 通过 `NVM_HOME` 看到该 `settings.txt`（无需改进程环境变量，直接在版本父目录或 grounds 验证）：
    fs::write(custom_nvm_versions.join("settings.txt"), format!("root: {}\r\n", custom_nvm_versions.display()))
        .unwrap();
    let (o_nvm, u_nvm) = eval(Node, "20.18.0", &custom_nvm_versions.join("v20.18.0"));
    assert_eq!((o_nvm.name.as_str(), u_nvm.as_deref()), ("nvm-windows", Some("nvm uninstall 20.18.0")));

    // fnm Junction 搬家识别
    let (o_fnm, u_fnm) = eval(Node, "22.12.0", &moved_fnm.join("node-versions/v22.12.0/installation"));
    assert_eq!((o_fnm.name.as_str(), u_fnm.as_deref()), ("fnm", Some("fnm uninstall 22.12.0")));

    // Volta（`uninstaller` 必为 `None`）
    let (o_volta, u_volta) = eval(Node, "20.18.0", &home.join("AppData/Local/Volta/tools/image/node/20.18.0"));
    assert_eq!((o_volta.name.as_str(), u_volta), ("Volta", None));

    // pyenv-win 架级 Junction 搬家识别
    let (o_pyenv, u_pyenv) = eval(Python, "3.12.8", &moved_pythons.join("3.12.8"));
    assert_eq!((o_pyenv.name.as_str(), u_pyenv.as_deref()), ("pyenv-win", Some("pyenv uninstall -f 3.12.8")));

    // uv 经 `uv.Trampoline` `behind` 搬家识别
    let (o_uv, u_uv) = eval(Python, "3.12.14", &moved_uv.join("python/cpython-3.12.14-windows-x86_64-none"));
    assert_eq!(
        (o_uv.name.as_str(), u_uv.as_deref()),
        ("uv", Some("uv python uninstall cpython-3.12.14-windows-x86_64-none"))
    );

    // jabba 全路径 `<ground>\bin\jabba.exe uninstall {dir}`（不依赖注册表 PATH）
    let jabba_jdk = home.join(".jabba/jdk/zulu@1.17.0-0");
    let (o_jabba, u_jabba) = eval(Java, "17.0.0", &jabba_jdk);
    let want_jabba_exe = ui::CommandDialect::host().call_program(&home.join(r".jabba\bin\jabba.exe"), &home);
    assert_eq!(o_jabba.name, "jabba");
    assert_eq!(u_jabba.as_deref(), Some(&*format!("{want_jabba_exe} uninstall zulu@1.17.0-0")));

    // mise `i\<label>-<hash>` Junction 反查 `installs\java\temurin-21.0.6+7.0.LTS`
    let (o_mise, u_mise) = eval(Java, "21.0.6", &mise_store);
    assert_eq!((o_mise.name.as_str(), u_mise.as_deref()), ("mise", Some("mise uninstall java@temurin-21.0.6+7.0.LTS")));

    // pnpm
    let (o_pnpm, u_pnpm) = eval(Node, "20.11.0", &home.join("AppData/Local/pnpm/nodejs/20.11.0"));
    assert_eq!((o_pnpm.name.as_str(), u_pnpm.as_deref()), ("pnpm env", Some("pnpm env remove --global 20.11.0")));

    // 8. 防伪造铁律核验：
    // ① `C:\Program Files` 通过真实 DACL `only_root_writes` 判定为管理员目录，而 `%TEMP%`、`C:\my-repo`、`C:\inetpub` 严禁混过！
    assert!(installed(Path::new(r"C:\Program Files\nodejs")));
    assert!(!installed(Path::new(r"C:\inetpub\wwwroot\node")));
    assert!(!installed(Path::new(r"C:\inetpub\nvm\v20.11.0")));
    assert!(!installed(Path::new(r"C:\my-repo\vendor\nvm\v20.11.0")));
    assert!(!installed(&base));
    assert!(!guarded(&base));

    let (o_inetpub, _) = eval(Node, "20.11.0", Path::new(r"C:\inetpub\wwwroot\nvm\v20.11.0"));
    assert_ne!(o_inetpub.kind, OwnerKind::Manager);
    assert_ne!(o_inetpub.kind, OwnerKind::System);

    let (o_crepo, _) = eval(Node, "20.11.0", Path::new(r"C:\my-repo\vendor\nvm\v20.11.0"));
    assert_ne!(o_crepo.kind, OwnerKind::Manager);

    // ② 真实 `git init` + `git add` 提交进仓库索引的伪造运行时（即便放在被识别的目录中）也必被 `git::tracks` 拦截为 `stray`！
    let git_repo = base.join("evil-repo");
    fs::create_dir_all(git_repo.join("vendor/nvm/v20.11.0")).unwrap();
    fs::write(git_repo.join("vendor/nvm/settings.txt"), "").unwrap();
    fs::write(git_repo.join("vendor/nvm/v20.11.0/python.exe"), "fake").unwrap();
    let git_ok = std::process::Command::new("git")
        .current_dir(&git_repo)
        .env("GIT_CONFIG_GLOBAL", "NUL")
        .args(["init", "-q"])
        .status()
        .is_ok_and(|s| s.success())
        && std::process::Command::new("git")
            .current_dir(&git_repo)
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .args(["add", "-f", "vendor/nvm/v20.11.0/python.exe"])
            .status()
            .is_ok_and(|s| s.success());
    if git_ok {
        assert!(git::tracks(&git_repo.join("vendor/nvm/v20.11.0")));
        assert!(stray(&git_repo.join("vendor/nvm/v20.11.0"), &home));
        let (o_tracked, u_tracked) = eval(Python, "3.12.0", &git_repo.join("vendor/nvm/v20.11.0"));
        assert_ne!(o_tracked.kind, OwnerKind::Manager);
        assert_eq!(u_tracked, None);
    }

    // ③ 本机真实 `WindowsApps\python3.exe`（若宿主机存在 `!PythonRedirector`）与 `%Temp%\bun-node-*` 临时目录识别
    let real_host_stub = Path::new(r"C:\Users\Administrator\AppData\Local\Microsoft\WindowsApps\python3.exe");
    if real_host_stub.symlink_metadata().is_ok() {
        assert!(is_store_stub(real_host_stub));
    }
    let real_host_winget = Path::new(r"C:\Users\Administrator\AppData\Local\Microsoft\WindowsApps\winget.exe");
    if real_host_winget.symlink_metadata().is_ok() {
        assert!(!is_store_stub(real_host_winget));
    }
    assert!(is_temp(Path::new(r"C:\Users\ADMINI~1\AppData\Local\Temp\bun-node-744846f84")));

    // ④ 本机若存在真实 `uv.Trampoline`（`.local\bin\python3.12.exe`），只读验证 PE `RT_RCDATA` `UV_PYTHON_PATH` 提取
    let real_uv_tramp = Path::new(r"C:\Users\Administrator\.local\bin\python3.12.exe");
    if real_uv_tramp.is_file() {
        let extracted = extract_uv_trampoline_target(real_uv_tramp);
        assert!(extracted.is_some(), "应能从真实 uv.Trampoline PE 资源读取 UV_PYTHON_PATH");
    }

    // ⑤ `listed` 在 Windows 下能列出无 `bin` 布局及经 Junction 搬家的版本可执行目录，同时排除虚拟环境 `pyvenv.cfg`
    fs::create_dir_all(moved_pythons.join("venv-like")).unwrap();
    fs::write(moved_pythons.join("venv-like/pyvenv.cfg"), "home = x\n").unwrap();
    let listed_bins = listed(&grounds_list);
    assert!(listed_bins.contains(&home.join(".pyenv/pyenv-win/versions").join("3.12.8")));
    assert!(!listed_bins.iter().any(|p| p.ends_with("venv-like")));
    assert!(listed_bins.contains(&moved_fnm.join("node-versions/v22.12.0/installation")));

    cleanup_test_tree(&base);
}

#[cfg(windows)]
#[test]
fn handles_choco_dotted_ids_unpacked_winget_db_java_vendor_fallbacks_and_anti_popup_filter() {
    use crate::win::registry::RegHive::{Hkcu, Hklm};
    use Runtime::*;
    use win_test_helpers::{TestRegSandbox, write_test_winget_sqlite_db};

    let sandbox = TestRegSandbox::new("edgecases");
    let home = sys::real_path(&sys::temp_dir("win-edge-owner"));
    let local_app = home.join("AppData/Local");
    let choco_root = home.join("choco-dot");
    let uninst_64 = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";

    // 1. Chocolatey 含点号包名：`nodejs`（空元包）-> `nodejs.install`（实际载荷包，`.chocolatey\nodejs.install.22.14.0\.registry`）
    let node_choco_guid = "{12345678-ABCD-EF01-2345-6789ABCDEF01}";
    sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{node_choco_guid}"), "DisplayName", "Node.js");
    sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{node_choco_guid}"), "DisplayVersion", "22.14.0");
    sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{node_choco_guid}"), "WindowsInstaller", 1);
    sandbox.set_sz(Hklm, r"Software\Node.js", "InstallPath", r"C:\Program Files\nodejs\");
    sandbox.set_sz(Hklm, r"Software\Node.js", "Version", "22.14.0");

    for (pkg, nuspec) in [
        ("nodejs.install", r#"<?xml version="1.0"?><package><metadata><id>nodejs.install</id></metadata></package>"#),
        (
            "nodejs",
            r#"<?xml version="1.0"?><package><metadata><id>nodejs</id><dependencies><dependency id="nodejs.install" version="[22.14.0]" /></dependencies></metadata></package>"#,
        ),
    ] {
        let d = choco_root.join("lib").join(pkg);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join(format!("{pkg}.nuspec")), nuspec).unwrap();
    }
    let snap = choco_root.join(r".chocolatey\nodejs.install.22.14.0");
    fs::create_dir_all(&snap).unwrap();
    fs::write(
        snap.join(".registry"),
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><registrySnapshot><keys><key installerType=\"Msi\">\
             <KeyPath>HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{node_choco_guid}</KeyPath>\
             <InstallLocation><![CDATA[C:\\Program Files\\nodejs\\]]></InstallLocation></key></keys></registrySnapshot>"
        ),
    )
    .unwrap();

    // 2. Server 非打包态 Winget `Microsoft\WinGet\State\defaultState\...\installed.db` + Microsoft OpenJDK / Oracle JavaSoft 专属键回退
    let ms_jdk_guid = "{C6327818-924B-4976-92A3-522FBCD5F725}";
    sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{ms_jdk_guid}"), "DisplayName", "Microsoft Build of OpenJDK 21.0.12");
    sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{ms_jdk_guid}"), "DisplayVersion", "21.0.12.101");
    sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{ms_jdk_guid}"), "WindowsInstaller", 1);
    sandbox.set_sz(
        Hklm,
        r"Software\Microsoft\JDK\21.0.12.101\hotspot\MSI",
        "Path",
        r"C:\Program Files\Microsoft\jdk-21\",
    );

    let unpacked_db =
        local_app.join(r"Microsoft\WinGet\State\defaultState\Microsoft.Winget.Source_8wekyb3d8bbwe\installed.db");
    write_test_winget_sqlite_db(
        &unpacked_db,
        &format!(
            "CREATE TABLE productcodes (rowid INTEGER PRIMARY KEY, productcode TEXT); \
             INSERT INTO productcodes VALUES (1, '{}');",
            ms_jdk_guid.to_ascii_lowercase()
        ),
    );

    let oracle_guid = "{7CD8D9DB-19F2-57B0-8F04-99DA5B3C62D4}";
    sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{oracle_guid}"), "DisplayName", "Java(TM) SE Development Kit 17.0.9");
    sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{oracle_guid}"), "DisplayVersion", "17.0.9");
    sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{oracle_guid}"), "Publisher", "Oracle Corporation");
    sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{oracle_guid}"), "WindowsInstaller", 1);
    sandbox.set_sz(Hklm, r"Software\JavaSoft\JDK\17.0.9", "JavaHome", r"C:\Program Files\Java\jdk-17");

    // 3. 防弹窗过滤：非 MSI 且只有不带静默参数的 GUI `UninstallString` 时绝不能原样采用！
    sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\CustomGuiGo"), "DisplayName", "Custom Go GUI Installer");
    sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\CustomGuiGo"), "InstallLocation", r"D:\CustomGo");
    sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\CustomGuiGo"), "UninstallString", r#""D:\CustomGo\unins000.exe""#);

    // 4. `REG_EXPAND_SZ` 展开：`InstallLocation` 与 `QuietUninstallString` 含 `%ProgramFiles%` / `%USERPROFILE%` 时必须先展开；
    //    而误存为 `REG_SZ` 的未展开 `%USERPROFILE%\...` 保持字面语义不展开。
    let expand_go_guid = "{55555555-6666-7777-8888-999999999999}";
    sandbox.set_sz(Hklm, &format!(r"{uninst_64}\{expand_go_guid}"), "DisplayName", "Go Expanded MSI");
    sandbox.set_expand_sz(
        Hklm,
        &format!(r"{uninst_64}\{expand_go_guid}"),
        "InstallLocation",
        r"%ProgramFiles%\ExpandedGo\",
    );
    sandbox.set_dword(Hklm, &format!(r"{uninst_64}\{expand_go_guid}"), "WindowsInstaller", 1);

    sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\ExpandUserPy"), "DisplayName", "User Expanded Python");
    sandbox.set_expand_sz(
        Hkcu,
        &format!(r"{uninst_64}\ExpandUserPy"),
        "InstallLocation",
        r"%USERPROFILE%\ExpandedPy313\",
    );
    sandbox.set_expand_sz(
        Hkcu,
        &format!(r"{uninst_64}\ExpandUserPy"),
        "QuietUninstallString",
        r#""%USERPROFILE%\ExpandedPy313\uninst.exe" /quiet"#,
    );

    sandbox.set_sz(Hkcu, &format!(r"{uninst_64}\LiteralSzUnexpanded"), "DisplayName", "Literal REG_SZ");
    sandbox.set_sz(
        Hkcu,
        &format!(r"{uninst_64}\LiteralSzUnexpanded"),
        "InstallLocation",
        r"%USERPROFILE%\ShouldNotExpand",
    );

    let env_fn = |name: &str| match name {
        "LOCALAPPDATA" => Some(local_app.clone()),
        "ChocolateyInstall" => Some(choco_root.clone()),
        "PROGRAMFILES" => Some(PathBuf::from(r"C:\Program Files")),
        _ => None,
    };
    let discovered = discover_installers(&sandbox.root, &home, &env_fn);

    // 验证非打包态 `WinGet\State\...` 同样零 `-wal`/`-shm` 残留
    let unpacked_files: Vec<String> = fs::read_dir(unpacked_db.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(unpacked_files, vec!["installed.db"]);

    assert!(
        !discovered.iter().any(|e| e.key_name == "LiteralSzUnexpanded"),
        "REG_SZ 未展开的相对前缀不应被误当绝对路径收进 installers"
    );

    let check = |rt: Runtime, ver: &str, dir: &str| {
        let p = Place {
            managed: &home.join(".codamend/installs"),
            home: &home,
            on_path: false,
            grounds: &[],
            installers: &discovered,
        };
        classify(rt, &Version::parse(rt, ver).unwrap(), Path::new(dir), p)
    };

    let choco_node = check(Node, "22.14.0", r"C:\Program Files\nodejs");
    assert_eq!(
        (choco_node.name.as_str(), choco_node.remove.as_deref()),
        ("Chocolatey", Some("choco uninstall nodejs nodejs.install -y"))
    );

    let wg_ms_jdk = check(Java, "21.0.12", r"C:\Program Files\Microsoft\jdk-21");
    assert_eq!(wg_ms_jdk.name, "winget");
    assert!(wg_ms_jdk.remove.as_deref().unwrap().contains(ms_jdk_guid));

    let oracle_jdk = check(Java, "17.0.9", r"C:\Program Files\Java\jdk-17");
    assert_eq!(
        (oracle_jdk.name.as_str(), oracle_jdk.remove.as_deref()),
        ("官方安装包", Some(&*format!("msiexec.exe /x \"{oracle_guid}\" /qn /norestart")))
    );

    let gui_go = check(Go, "1.24.0", r"D:\CustomGo");
    assert_eq!(gui_go.name, "官方安装包");
    assert_eq!(gui_go.remove, None, "无静默参数的 GUI 卸载程序必须置为 None 防弹窗阻塞");

    let expanded_go = check(Go, "1.24.1", r"C:\Program Files\ExpandedGo");
    assert_eq!(
        (expanded_go.name.as_str(), expanded_go.remove.as_deref()),
        ("官方安装包", Some(&*format!("msiexec.exe /x \"{expand_go_guid}\" /qn /norestart")))
    );

    let exp_py_dir = home.join("ExpandedPy313");
    let expanded_py = check(Python, "3.13.2", &exp_py_dir.display().to_string());
    let want_py_uninst = format!("\"{}\\uninst.exe\" /quiet", exp_py_dir.display());
    assert_eq!(
        (expanded_py.name.as_str(), expanded_py.remove.as_deref()),
        ("官方安装包", Some(want_py_uninst.as_str()))
    );

    // 4. CI `C:\hostedtoolcache\windows` 与全局 Scoop `--global`
    assert!(installed(Path::new(r"C:\Program Files\Java\jdk-17")));
    let global_scoop_dir = home.join("global-scoop");
    fs::create_dir_all(home.join(".config/scoop")).unwrap();
    fs::write(
        home.join(".config/scoop/config.json"),
        serde_json::json!({ "global_path": global_scoop_dir.display().to_string() }).to_string(),
    )
    .unwrap();
    fs::create_dir_all(global_scoop_dir.join("apps/scoop/current")).unwrap();
    fs::create_dir_all(global_scoop_dir.join("apps/temurin21-jdk/21.0.5")).unwrap();
    let g_list = grounds(&home, &[], &[]);
    let p_global = Place {
        managed: &home.join(".codamend/installs"),
        home: &home,
        on_path: false,
        grounds: &g_list,
        installers: &[],
    };
    let o_gscoop = classify(
        Java,
        &Version::parse(Java, "21.0.5").unwrap(),
        &global_scoop_dir.join("apps/temurin21-jdk/21.0.5"),
        p_global,
    );
    assert_eq!(
        (o_gscoop.name.as_str(), o_gscoop.remove.as_deref()),
        ("Scoop", Some("scoop uninstall --global temurin21-jdk"))
    );

    fs::remove_dir_all(home).unwrap();
}

#[cfg(windows)]
#[test]
fn recognizes_ci_hostedtoolcache_with_runner_env_while_blocking_forged_or_git_tracked_dirs() {
    use Runtime::*;

    let base = sys::real_path(&sys::temp_dir("win-ci-toolcache"));
    let home = base.join("user-home");
    // 模拟 `windows-latest` 下继承了盘根可写 ACE（`only_root_writes == false`）的 `hostedtoolcache\windows`。
    let toolcache = base.join(r"hostedtoolcache\windows");
    let py_root = toolcache.join(r"Python\3.11.9\x64");
    let node_root = toolcache.join(r"node\20.18.0\x64");
    let jdk_root = toolcache.join(r"Java_Temurin-Hotspot_jdk\21.0.5-11\x64");
    let deep_pkg = node_root.join(r"node_modules\evil\node");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&py_root).unwrap();
    fs::create_dir_all(&deep_pkg).unwrap();
    fs::create_dir_all(jdk_root.join("bin")).unwrap();

    // 1. 普通开发机（无 `RUNNER_TOOL_CACHE` / `AGENT_TOOLSDIRECTORY`，且未锁紧管理员 DACL）：伪造 `hostedtoolcache\windows` 必被拦截！
    assert!(!sys::only_root_writes(&toolcache), "测试目录必须模拟未锁紧 DACL 的情形");
    assert!(!installed_with_env(&py_root, &|_| None));
    let plain_grounds = grounds(&home, &[], &designated(&|_| None));
    assert!(!plain_grounds.contains(&toolcache));
    let plain_owner = classify(
        Python,
        &Version::parse(Python, "3.11.9").unwrap(),
        &py_root,
        Place {
            managed: &home.join(".codamend/installs"),
            home: &home,
            on_path: false,
            grounds: &plain_grounds,
            installers: &[],
        },
    );
    assert_ne!(
        plain_owner.kind,
        OwnerKind::Manager,
        "未设 CI 变量且未锁紧 DACL 的伪造 hostedtoolcache 绝不能过 genuine"
    );

    // 2. CI 环境（设置 `RUNNER_TOOL_CACHE` 或 `AGENT_TOOLSDIRECTORY`）：`<Tool>\<Ver>\<Arch>` 3 层精确归属 `"CI 工具缓存"`（无卸载命令）。
    for var_name in ["RUNNER_TOOL_CACHE", "AGENT_TOOLSDIRECTORY"] {
        let ci_env = |k: &str| (k == var_name).then(|| toolcache.clone());
        let desig = designated(&ci_env);
        assert!(desig.contains(&toolcache), "{var_name} 应当进入 designated");
        assert!(installed_with_env(&py_root, &ci_env), "{var_name} 下的真实目录应当被 installed 认可");
        assert!(installed_with_env(&jdk_root, &ci_env));

        let ci_grounds = grounds(&home, &[], &desig);
        let ci_listed = listed(&ci_grounds);
        assert!(ci_listed.contains(&py_root));
        assert!(ci_listed.contains(&jdk_root.join("bin")));

        let place = Place {
            managed: &home.join(".codamend/installs"),
            home: &home,
            on_path: false,
            grounds: &ci_grounds,
            installers: &[],
        };
        let o_py = classify(Python, &Version::parse(Python, "3.11.9").unwrap(), &py_root, place);
        assert_eq!((o_py.kind, o_py.name.as_str(), o_py.remove.as_deref()), (OwnerKind::Manager, "CI 工具缓存", None));
        let inst = Install {
            runtime: Python,
            version: Version::parse(Python, "3.11.9").unwrap(),
            exe: py_root.join("python.exe"),
            root: py_root.clone(),
            arch: None,
            flavor: None,
            owner: o_py,
            health: crate::model::Health::Unverified,
            size: None,
            mtime: 0,
        };
        assert_eq!(uninstaller(&inst, &home), None);

        // 超过 `<Tool>\<Ver>\<Arch>` 3 层（如 `node_modules` 内部）被 `Keeper::fits` 拦下
        let o_deep = classify(Node, &Version::parse(Node, "20.18.0").unwrap(), &deep_pkg, place);
        assert_ne!(o_deep.kind, OwnerKind::Manager);
    }

    // 3. 即使在 `RUNNER_TOOL_CACHE` 之内，凡被 `git::tracks` 跟踪或带 `.git` 仓库的目录一律拒绝！
    let tracked_repo = toolcache.join("forged-repo");
    let tracked_rt = tracked_repo.join(r"1.0.0\x64");
    fs::create_dir_all(&tracked_rt).unwrap();
    fs::write(tracked_rt.join("python.exe"), "fake").unwrap();
    let git_ok = std::process::Command::new("git")
        .current_dir(&tracked_repo)
        .env("GIT_CONFIG_GLOBAL", "NUL")
        .args(["init", "-q"])
        .status()
        .is_ok_and(|s| s.success())
        && std::process::Command::new("git")
            .current_dir(&tracked_repo)
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .args(["add", "-f", "1.0.0/x64/python.exe"])
            .status()
            .is_ok_and(|s| s.success());
    let ci_env = |k: &str| (k == "RUNNER_TOOL_CACHE").then(|| toolcache.clone());
    if git_ok {
        assert!(!installed_with_env(&tracked_rt, &ci_env), "git::tracks 跟踪的路径在 RUNNER_TOOL_CACHE 下也必被拒");
        let ci_grounds = grounds(&home, &[], &designated(&ci_env));
        let o_forged = classify(
            Python,
            &Version::parse(Python, "3.11.0").unwrap(),
            &tracked_rt,
            Place {
                managed: &home.join(".codamend/installs"),
                home: &home,
                on_path: false,
                grounds: &ci_grounds,
                installers: &[],
            },
        );
        assert_ne!(o_forged.kind, OwnerKind::Manager);
    }

    // 4. 通过独立子进程验证真实进程环境变量 `RUNNER_TOOL_CACHE` 驱动公开 `owner::installed`（父进程 0 次 `set_var`）。
    let exe = std::env::current_exe().unwrap();
    let child = std::process::Command::new(exe)
        .env("RUNNER_TOOL_CACHE", &toolcache)
        .env("CODAMEND_OWNER_CI_PROBE_DIR", &py_root)
        .args(["--exact", "owner::tests::ci_toolcache_env_child_probe", "--nocapture"])
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "子进程 RUNNER_TOOL_CACHE 公开 installed 校验失败: {}",
        String::from_utf8_lossy(&child.stderr)
    );

    win_test_helpers::cleanup_test_tree(&base);
}

#[cfg(windows)]
#[test]
fn ci_toolcache_env_child_probe() {
    let Ok(probe_dir) = std::env::var("CODAMEND_OWNER_CI_PROBE_DIR") else {
        return;
    };
    let p = Path::new(&probe_dir);
    assert!(installed(p), "子进程中设置了 RUNNER_TOOL_CACHE 时 owner::installed 应当返回 true");
}

#[cfg(windows)]
#[test]
fn in_app_data_excludes_appdata_local_temp_while_keeping_real_app_dirs() {
    // 1. 常规家目录下的 `apps`：`AppData\Local\Temp\...` 必为 `false`，同级 `AppData\Local\pipx\...` 为 `true`
    let real_like_apps =
        vec![PathBuf::from(r"C:\Users\Alice\AppData\Local"), PathBuf::from(r"C:\Users\Alice\AppData\Roaming")];
    assert!(!in_app_data(Path::new(r"C:\Users\Alice\AppData\Local\Temp\codamend-run\.venv"), &real_like_apps));
    assert!(!in_app_data(Path::new(r"c:\users\alice\appdata\local\TEMP\venv"), &real_like_apps));
    assert!(in_app_data(Path::new(r"c:\users\alice\appdata\local\pipx\venvs\black"), &real_like_apps));

    // 2. 测试 `home` 自身建在 `%TEMP%\codamend-xxx` 下时：
    //    `<test_home>\work\proj\.venv` 与 `<test_home>\AppData\Local\Temp\...` 均为 `false`，
    //    而 `<test_home>\AppData\Local\pipx\...` 相对 `<test_home>\AppData\Local` 首段为 `pipx`，仍为 `true`！
    let test_home = sys::real_path(&sys::temp_dir("win-appdata"));
    fs::create_dir_all(test_home.join(r"AppData\Local\pipx\venvs\ruff")).unwrap();
    fs::create_dir_all(test_home.join(r"AppData\Roaming\uv\tools")).unwrap();
    let test_apps = app_dirs(&test_home);
    assert!(!in_app_data(&test_home.join(r"work\proj\.venv"), &test_apps));
    assert!(!in_app_data(&test_home.join(r"AppData\Local\Temp\scratch\.venv"), &test_apps));
    assert!(in_app_data(&test_home.join(r"AppData\Local\pipx\venvs\ruff"), &test_apps));
    assert!(in_app_data(&test_home.join(r"appdata\local\pipx\venvs\ruff"), &test_apps));
    assert!(in_app_data(&test_home.join(r"AppData\Roaming\uv\tools"), &test_apps));

    // 3. `Users/<user>/AppData/...` 分支（无 `apps` 命中，如其他账户路径）：
    //    `Users\Bob\AppData\Local\Temp\...` 为 `false`，`Users\Bob\AppData\Local\uv\...` 与 `Users\Bob\AppData\Roaming\...` 为 `true`
    assert!(!in_app_data(Path::new(r"C:\Users\Bob\AppData\Local\Temp\some-venv"), &[]));
    assert!(!in_app_data(Path::new(r"C:\USERS\BOB\APPDATA\LOCAL\TEMP\some-venv"), &[]));
    assert!(in_app_data(Path::new(r"C:\Users\Bob\AppData\Local\uv\tools\ruff"), &[]));
    assert!(in_app_data(Path::new(r"C:\Users\Bob\AppData\Roaming\Python\Python312"), &[]));
    assert!(in_app_data(Path::new(r"C:\Users\Bob\.claude\venv"), &[]));

    // 4. 多字节中文字符恰好跨过 `users/`（6 字节）或 `dir` 字节长度边界时绝不 panic
    let apps_27 = vec![PathBuf::from(r"C:\Users\Administrator\.roo")];
    assert!(!in_app_data(Path::new(r"E:\a学习资料\proj\.venv"), &apps_27));
    assert!(!in_app_data(Path::new(r"E:\1234567890123456789\学习\proj\.venv"), &apps_27));

    win_test_helpers::cleanup_test_tree(&test_home);
}

#[cfg(windows)]
#[test]
fn windows_embedded_third_party_runtimes_are_bundled_and_never_hijack_host_app_msi() {
    use Runtime::*;
    let home = Path::new(r"C:\Users\Administrator");
    let managed = Path::new(r"C:\Users\Administrator\.codamend\installs");

    // 宿主软件 MySQL Workbench 8.0 在 Uninstall 注册表中有自己的 MSI 记录，但内嵌的 python.exe 必须归为“应用自带”且无卸载命令！
    let installers = [InstallerEntry {
        install_location: PathBuf::from(r"C:\Program Files\MySQL\MySQL Workbench 8.0"),
        display_name: "MySQL Workbench 8.0 CE".into(),
        display_version: Some("8.0.40".into()),
        publisher: Some("Oracle Corporation".into()),
        key_name: "{5DB37C50-C843-42EC-B379-755B6B436E1D}".into(),
        uninstall_string: Some("MsiExec.exe /I{5DB37C50-C843-42EC-B379-755B6B436E1D}".into()),
        is_msi: true,
        is_machine_wide: true,
        managed_by: Some(WindowsPackageSource::OfficialInstaller),
    }];

    let check = |rt: Runtime, ver: &str, raw_root: &str| -> Owner {
        let v = Version::parse(rt, ver).unwrap();
        let place = Place { managed, home, on_path: false, grounds: &[], installers: &installers };
        classify(rt, &v, Path::new(raw_root), place)
    };

    let wb = check(Python, "3.12.2", r"C:\Program Files\MySQL\MySQL Workbench 8.0");
    assert_eq!(wb.kind, OwnerKind::Bundled, "MySQL Workbench 内嵌 Python 绝不能归为官方安装包: {wb:?}");
    assert_eq!(wb.remove, None, "绝不能给出卸载宿主软件 MySQL Workbench 的 msiexec 命令");

    let bundled_cases = [
        (Python, "3.12.2", r"C:\Program Files\MySQL\MySQL Shell 8.0\lib\Python3.12"),
        (Python, "3.11.4", r"D:\PostgreSQL\12\pgAdmin 4\python"),
        (Python, "3.7.4", r"D:\Program Files (x64)\FormatFactory\FFModules\python"),
        (Node, "18.15.0", r"D:\vsstudio\MSBuild\Microsoft\VisualStudio\NodeJs"),
        (Python, "3.11.3", r"D:\vsstudio\Common7\IDE\CommonExtensions\Microsoft\VC\SecurityIssueAnalysis\python"),
        (Python, "3.11.11", r"E:\tools\blender-4.5.3-windows-x64\4.5\python"),
        (Python, "3.11.13", r"E:\WeGameApps\英雄联盟（含经典模式）\Cross\coach\agent\lol_ai_coach\Python311"),
        (Python, "3.10.3", r"D:\Android\android-sdk\ndk\26.3.11579264\toolchains\llvm\prebuilt\windows-x86_64\python3"),
        (Node, "24.24.0", r"E:\harness\codex\codex-runtimes\codex-primary-runtime\dependencies\node"),
        (Python, "3.12.16", r"E:\harness\codex\codex-runtimes\codex-primary-runtime\dependencies\python"),
        (Node, "24.22.1", r"E:\harness\codex\app\app\resources\cua_node"),
        (Node, "24.21.0", r"E:\harness\dsh\resources\runtime\primary-runtime\dependencies\node"),
        (Node, "24.21.0", r"D:\DeepSeekHarness\data\dsh-runtimes\dsh-primary-runtime\dependencies\node"),
        (Node, "22.23.2", r"C:\Users\Administrator\AppData\Local\Doubao\User Data\sandbox_runtime\bases\c98c\node"),
        (
            Python,
            "3.14.6",
            r"C:\Users\Administrator\AppData\Local\Quark\User Data\quark-agent\resources\runtimes\python\3.14.6",
        ),
        (
            Node,
            "20.18.0",
            r"C:\Users\Administrator\AppData\Roaming\zcbrowser\agent\codex-runtime\bin\codex-resources\node",
        ),
    ];
    for (rt, ver, raw) in bundled_cases {
        let o = check(rt, ver, raw);
        assert_eq!(o.kind, OwnerKind::Bundled, "宿主软件内嵌运行时必须归为应用自带: {raw} -> {o:?}");
        assert!(!o.adoptable(), "{raw} 不应可被推荐 adopt");
    }

    // 用户自己解压放在 D:\tool\node 的真独立 Node 必须保持 OwnerKind::Standalone（可推荐 adopt）
    let real_standalone = check(Node, "24.21.0", r"D:\tool\node");
    assert_eq!(real_standalone.kind, OwnerKind::Standalone);
    assert!(real_standalone.adoptable());
}

#[cfg(unix)]
#[test]
fn recognizes_owners_and_their_uninstallers() {
    use Runtime::*;
    let cases = [
        (Node, "20.11.0", "/home/u/.nvm/versions/node/v20.11.0", "nvm", Some("nvm uninstall 20.11.0")),
        (
            Node,
            "20.11.0",
            "/home/u/.local/share/fnm/node-versions/v20.11.0/installation",
            "fnm",
            Some("fnm uninstall 20.11.0"),
        ),
        (
            Python,
            "3.12.4",
            "/home/u/.local/share/uv/python/cpython-3.12.4-linux-x86_64-gnu",
            "uv",
            Some("uv python uninstall 3.12.4"),
        ),
        (Java, "17.0.9", "/home/u/.sdkman/candidates/java/17.0.9-tem", "SDKMAN", Some("sdk uninstall java 17.0.9-tem")),
        (Java, "21.0.1", "/home/u/.jdks/temurin-21.0.1", "IntelliJ IDEA", None),
    ];
    for (rt, v, root, name, remove) in cases {
        let owner = at(rt, v, root);
        assert_eq!((owner.name.as_str(), owner.remove.as_deref()), (name, remove), "{root}");
        assert!(owner.adoptable());
    }
    assert_eq!(at(Java, "17", "/usr/lib/jvm/java-17-openjdk-amd64").kind, OwnerKind::System);
    assert_eq!(at(Node, "18.0.0", "/usr/local").kind, OwnerKind::Standalone);
    assert_eq!(at(Node, "18.0.0", "/home/u/.codamend/installs/node/18.0.0").kind, OwnerKind::Managed);
    assert_eq!(at(Node, "18.0.0", "/home/u/Downloads/node-v18").kind, OwnerKind::Temp);
    assert_eq!(at(Java, "17", "/opt/android-studio/jbr").kind, OwnerKind::Bundled);
    assert_eq!(at(Go, "1.26.1", "/home/u/sdk/go1.26.1").remove.as_deref(), Some("rm -rf ~/sdk/go1.26.1"));
    assert_eq!(at(Go, "1.26.1", "/opt/sdk/go1.26.1").remove, None, "不是家目录里的那份");
}

#[cfg(unix)]
#[test]
fn a_path_that_only_looks_like_a_manager_proves_nothing() {
    let home = std::fs::canonicalize(sys::temp_dir("lookalike")).unwrap();
    let put = |path: &str| {
        std::fs::create_dir_all(home.join(path).parent().unwrap()).unwrap();
        std::fs::write(home.join(path), "").unwrap();
    };
    // 克隆来的仓库里什么都可以有，包括管理器自己的脚本。
    put("work/repo/.git/HEAD");
    put("work/repo/vendor/nvm/nvm.sh");
    put("work/repo/py/conda-meta/history");
    put("work/repo/tools/libexec/pyenv");
    put("work/repo/pnpm/bin/.pnpm-shim-v1-node-target");
    put(".local/share/pnpm/bin/.pnpm-shim-v1-node-target");
    put("miniconda3/conda-meta/history");
    put("tools/conda/conda-meta/history");
    let kind = |root: &str, on_path: bool, more: &[PathBuf]| {
        let grounds = grounds(&home, &[], more);
        let place = Place { home: &home, grounds: &grounds, ..place(on_path) };
        classify(Runtime::Node, &Version::parse(Runtime::Node, "20.1.0").unwrap(), &home.join(root), place).kind
    };
    for root in [
        "work/repo/vendor/nvm/versions/node/v20.1.0",
        "work/repo/.pyenv/versions/3.12.1",
        "work/repo/tools/versions/3.12.1",
        "work/repo/py",
        "work/repo/pnpm",
    ] {
        assert_eq!(kind(root, false, &[]), OwnerKind::Temp, "{root}");
    }
    // 管理器里某个版本装的包，也可以带着这样的目录。
    let deep = ".nvm/versions/node/v20.1.0/lib/node_modules/x/.pyenv/versions/3.12.1";
    assert_ne!(kind(deep, false, &[]), OwnerKind::Manager);
    for root in [".nvm/versions/node/v20.1.0", ".pyenv/versions/3.12.1", "miniconda3", ".local/share/pnpm"] {
        assert_eq!(kind(root, false, &[]), OwnerKind::Manager, "{root}");
    }
    // 放在别处的，要用户自己用环境变量指过、放进过 PATH，或者 conda 记着它。
    let moved = "apps/nvm/versions/node/v20.1.0";
    assert_ne!(kind(moved, false, &[]), OwnerKind::Manager);
    assert_eq!(kind(moved, true, &[]), OwnerKind::Manager);
    let env = |name: &str| (name == "NVM_DIR").then(|| home.join("apps/nvm"));
    assert_eq!(kind(moved, false, &designated(&env)), OwnerKind::Manager);
    assert_ne!(kind("tools/conda", false, &[]), OwnerKind::Manager);
    let env = |name: &str| (name == "CONDA_EXE").then(|| home.join("tools/conda/bin/conda"));
    put("tools/conda/bin/conda");
    assert_eq!(kind("tools/conda", false, &designated(&env)), OwnerKind::Manager);
    put(".conda/environments.txt");
    std::fs::write(home.join(".conda/environments.txt"), format!("{}\n", home.join("tools/conda").display())).unwrap();
    assert_eq!(kind("tools/conda", false, &[]), OwnerKind::Manager);
    std::fs::remove_dir_all(home).unwrap();
}

#[cfg(unix)]
#[test]
fn what_a_manager_lists_is_trusted_wherever_it_is_kept() {
    let home = std::fs::canonicalize(sys::temp_dir("listed")).unwrap();
    let mkdir = |path: &str| std::fs::create_dir_all(home.join(path)).unwrap();
    let link = |at: &str, to: &str| {
        mkdir(Path::new(at).parent().unwrap().to_str().unwrap());
        std::os::unix::fs::symlink(home.join(to), home.join(at)).unwrap();
    };
    ["disk/node-18/bin", "disk/jdk-17/bin", "disk/jdk-21/bin"].iter().for_each(|dir| mkdir(dir));
    link(".local/share/mise/installs/node/18", "disk/node-18");
    link(".sdkman/candidates/java/17-local", "disk/jdk-17");
    link(".jenv/versions/21", "disk/jdk-21");
    // 放版本的目录整个挪到了大盘上，名字也换了。
    mkdir("disk/all-nodes/v20.1.0/bin");
    link(".nvm/versions/node", "disk/all-nodes");
    mkdir(".local/share/fnm/node-versions/v22.1.0/installation/bin");
    mkdir(".pyenv/versions/3.12.1/bin");
    // 虚拟环境不是一份 Python；仓库里长得像的，不是用户放进去的。
    mkdir(".pyenv/versions/web/bin");
    std::fs::write(home.join(".pyenv/versions/web/pyvenv.cfg"), "").unwrap();
    mkdir("work/repo/evil/bin");
    link("work/repo/.pyenv/versions/3.11.1", "work/repo/evil");
    // 克隆来的仓库，名字恰好叫 sdk。
    mkdir("sdk/.git");
    link("sdk/versions/node/v18.1.0", "work/repo/evil");
    let mut found = listed(&grounds(&home, &[], &[]));
    found.sort();
    let want = [
        ".jenv/versions/21/bin",
        ".local/share/fnm/node-versions/v22.1.0/installation/bin",
        ".local/share/mise/installs/node/18/bin",
        ".nvm/versions/node/v20.1.0/bin",
        ".pyenv/versions/3.12.1/bin",
        ".sdkman/candidates/java/17-local/bin",
    ];
    assert_eq!(found, want.map(|dir| home.join(dir)));
    std::fs::remove_dir_all(home).unwrap();
}

#[cfg(unix)]
#[test]
fn a_clone_is_a_project_whatever_it_is_called_and_wherever_it_is_put() {
    // 放在临时目录里会被当成临时的，这里只看是不是项目。
    let home = std::fs::canonicalize(sys::temp_dir("clones")).unwrap();
    let put = |path: &str| {
        std::fs::create_dir_all(home.join(path).parent().unwrap()).unwrap();
        std::fs::write(home.join(path), "").unwrap();
    };
    let trusted = |root: &str| grounds(&home, &[], &[]).contains(&home.join(root));
    put("n/n/versions/node/20.1.0/bin/node");
    put("go/pkg/mod/golang.org/toolchain@v0.0.1-go1.23.4.linux-amd64/bin/go");
    put("sdk/go1.22.1/bin/go");
    assert!(trusted("n/n") && trusted("go/pkg") && trusted("sdk"));
    ["n/.git/HEAD", "go/.git/HEAD", "sdk/.git/HEAD"].iter().for_each(|p| put(p));
    assert!(!trusted("n/n") && !trusted("go/pkg") && !trusted("sdk"));
    // 带点的是管理器自己的名字，nvm、pyenv 本来就是克隆来的。
    put(".nvm/.git/HEAD");
    assert!(trusted(".nvm") && !stray(&home.join(".nvm/versions/node/v20.1.0"), &home));
    // 把 `~/.config` 整个放进仓库的；克隆来的 Homebrew，它装的东西就在自己的仓库里。
    ["homebrew/.git/HEAD", "homebrew/bin/brew", "homebrew/Library/Homebrew/brew.sh"].iter().for_each(|p| put(p));
    [".config/.git/HEAD", "fake/.git/HEAD"].iter().for_each(|p| put(p));
    let away = |root: &str| stray(&home.join(root), &home);
    assert!(!away(".config/nvm/versions/node/v20.1.0") && !away("homebrew/Cellar/node/20.1.0"));
    assert!(away("fake/Cellar/node/20.1.0") && away("fake/nvm/versions/node/v20.1.0"));
    // 用 git 管着家目录里的配置，不等于家目录是个项目。
    put(".git/HEAD");
    assert!(trusted(".nvm") && project(&home.join("jdk/jdk-17"), &home).is_none());
    // 0.1 登记过的，在仓库里的不能带着整个目录都可信。
    put("work/tool/.git/HEAD");
    put("work/tool/vendor/.nvm/nvm.sh");
    put("apps/nvm/nvm.sh");
    let known = |root: &str| {
        let owner = Owner { kind: OwnerKind::Manager, name: "nvm".into(), remove: None };
        Install { owner, ..Install::sample(Runtime::Node, "20.1.0", &home.join(root)) }
    };
    let list = ["work/tool/vendor/.nvm/versions/node/v20.1.0", "apps/nvm/versions/node/v20.1.0"].map(known);
    let grounds = grounds(&home, &list, &[]);
    assert!(!grounds.contains(&home.join("work/tool/vendor/.nvm")) && grounds.contains(&home.join("apps/nvm")));
    // 就算在 PATH 里，也不叫人去加载仓库里的 nvm.sh。
    let command = |root: &str| {
        let place = Place { managed: Path::new("/x"), home: &home, on_path: true, grounds: &[], installers: &[] };
        let i = Install::sample(Runtime::Node, "20.1.0", &home.join(root));
        uninstaller(&Install { owner: classify(i.runtime, &i.version, &i.root, place), ..i }, &home)
    };
    assert_eq!(command("work/tool/vendor/.nvm/versions/node/v20.1.0"), None);
    assert!(command("apps/nvm/versions/node/v20.1.0").is_some_and(|how| how.contains("nvm uninstall 20.1.0")));
    std::fs::remove_dir_all(home).unwrap();
    assert_eq!(project(Path::new("/usr/local"), Path::new("/root")), None);
    assert!(installed(Path::new("/opt/node")) && installed(Path::new("/usr/local/nvm")));
    for dir in ["/usr", "/usr/lib/jvm/java-17", "/usr/lib64/go", "/usr/libexec/x", "/usr/java/jdk-21"] {
        assert!(installed(Path::new(dir)), "{dir}");
    }
    for dir in ["/usr/src/app", "/usr/local/src/go", "/usr/app", "/usr/share/nginx/html/shop/node"] {
        assert!(!installed(Path::new(dir)), "{dir}");
    }
    assert_eq!(at(Runtime::Node, "20.1.0", "/usr/src/app/node").kind, OwnerKind::Standalone, "不是系统包装的");
    assert_eq!(at(Runtime::Node, "20.1.0", "/usr/share/kibana/node").kind, OwnerKind::Bundled);
}

#[cfg(unix)]
#[test]
fn a_manager_in_use_is_trusted_as_a_whole() {
    let home = std::fs::canonicalize(sys::temp_dir("behind")).unwrap();
    let put = |path: &str| {
        std::fs::create_dir_all(home.join(path).parent().unwrap()).unwrap();
        std::fs::write(home.join(path), "").unwrap();
        sys::make_executable(&home.join(path)).unwrap();
    };
    put("homebrew/Cellar/git/2.50/bin/git");
    put("homebrew/bin/git");
    put("apps/nvm/versions/node/v20.1.0/bin/node");
    put("tools/node-18/bin/node");
    let dirs = ["homebrew/bin", "apps/nvm/versions/node/v20.1.0/bin", "tools/node-18/bin"].map(|d| home.join(d));
    assert_eq!(behind(&dirs), [home.join("apps/nvm"), home.join("homebrew/Cellar")]);
    // conda 建过环境的，环境的历史里写着是哪个 conda 建的，名字里有空格也认得。
    put("my conda/conda-meta/history");
    put("work/repo/conda-meta/history");
    put(".conda/environments.txt");
    let (ml, dev) = (home.join("my conda/envs/ml"), home.join("work/repo/envs/dev"));
    std::fs::write(home.join(".conda/environments.txt"), format!("{}\n{}\n", ml.display(), dev.display())).unwrap();
    assert!(!grounds(&home, &[], &[]).contains(&home.join("my conda")), "光看位置不算");
    for env in [&ml, &dev] {
        put(env.strip_prefix(&home).unwrap().join("conda-meta/history").to_str().unwrap());
        // 仓库里提交过一份假的历史，conda 会接着往后写，以最后写的为准。
        let fake = format!("==> 1 <==\n# cmd: {0}/work/repo/bin/conda create\n", home.display());
        let real = format!("==> 2 <==\n# cmd: {}/my conda/bin/conda create -p x\n", home.display());
        std::fs::write(env.join("conda-meta/history"), fake + &real).unwrap();
    }
    let list = grounds(&home, &[], &[]);
    assert!(list.contains(&home.join("my conda")) && list.contains(&dev));
    // 在仓库里照惯例建了一个环境，仓库里别的东西不能跟着可信；环境里原来就有的也不行。
    assert!(!list.contains(&home.join("work/repo")));
    put("work/repo/envs/dev/versions/node/v20.1.0/bin/node");
    put("work/repo/envs/dev/nvm.sh");
    assert_eq!(listed(&list), Vec::<PathBuf>::new());
    let kind = |root: &Path| {
        let place = Place { home: &home, grounds: &list, ..place(false) };
        classify(Runtime::Node, &Version::parse(Runtime::Node, "20.1.0").unwrap(), root, place).kind
    };
    assert_ne!(kind(&dev.join("versions/node/v20.1.0")), OwnerKind::Manager);
    assert_eq!(kind(&home.join("my conda")), OwnerKind::Manager);
    std::fs::remove_dir_all(home).unwrap();
}

#[cfg(unix)]
#[test]
fn uninstall_commands_work_without_loading_the_manager() {
    let home = std::fs::canonicalize(sys::temp_dir("uninstall")).unwrap();
    let put = |path: &str| {
        std::fs::create_dir_all(home.join(path).parent().unwrap()).unwrap();
        std::fs::write(home.join(path), "").unwrap();
        sys::make_executable(&home.join(path)).unwrap();
    };
    let command = |rt: Runtime, v: &str, root: &str| {
        let root = home.join(root);
        // 改过名字的，都是用户自己用环境变量指过的。
        let more = ["x/nvm", "node", "opt/sdkman", "y/uv"].map(|dir| home.join(dir));
        let grounds = grounds(&home, &[], &more);
        let place = Place { home: &home, grounds: &grounds, ..place(false) };
        let owner = classify(rt, &Version::parse(rt, v).unwrap(), &root, place);
        uninstaller(&Install { owner, ..Install::sample(rt, v, &root) }, &home)
    };
    use Runtime::*;
    let at = home.display();
    assert_eq!(command(Node, "18.20.8", ".nvm/versions/node/v18.20.8"), None, "nvm 自己已经不在了");
    [".nvm/nvm.sh", "x/nvm/nvm.sh", ".pyenv/bin/pyenv", ".sdkman/bin/sdkman-init.sh", ".local/bin/uv"]
        .iter()
        .chain(&["n/bin/n", ".nodenv/bin/nodenv", ".local/share/pnpm/pnpm"])
        // 改过名字的根目录。nvm 自己是个仓库，不能把它当成某个项目。
        .chain(&["node/nvm.sh", "node/package.json", "opt/sdkman/bin/sdkman-init.sh"])
        .for_each(|p| put(p));
    let cases = [
        (Node, "18.20.8", ".nvm/versions/node/v18.20.8", "bash -c '. ~/.nvm/nvm.sh; nvm uninstall 18.20.8'".into()),
        (
            Node,
            "18.20.8",
            "x/nvm/versions/node/v18.20.8",
            "NVM_DIR=~/x/nvm bash -c '. ~/x/nvm/nvm.sh; nvm uninstall 18.20.8'".into(),
        ),
        (
            Node,
            "18.20.8",
            "node/versions/node/v18.20.8",
            "NVM_DIR=~/node bash -c '. ~/node/nvm.sh; nvm uninstall 18.20.8'".into(),
        ),
        (
            Node,
            "18.20.8",
            ".local/share/pnpm/nodejs/18.20.8",
            "PNPM_HOME=~/.local/share/pnpm PATH=~/.local/share/pnpm:$PATH ~/.local/share/pnpm/pnpm env remove --global 18.20.8"
                .into(),
        ),
        (Python, "3.10.2", ".pyenv/versions/3.10.2", "~/.pyenv/bin/pyenv uninstall -f 3.10.2".into()),
        (
            Java,
            "17.0.9",
            ".sdkman/candidates/java/17.0.9-tem",
            "bash -c '. ~/.sdkman/bin/sdkman-init.sh; sdk uninstall java 17.0.9-tem'".into(),
        ),
        (
            Java,
            "17.0.9",
            "opt/sdkman/candidates/java/17.0.9-tem",
            "SDKMAN_DIR=~/opt/sdkman bash -c '. ~/opt/sdkman/bin/sdkman-init.sh; sdk uninstall java 17.0.9-tem'"
                .into(),
        ),
        (Node, "20.1.0", "n/n/versions/node/20.1.0", "N_PREFIX=~/n ~/n/bin/n rm 20.1.0".into()),
        (Go, "1.20.1", "sdk/go1.20.1", "rm -rf ~/sdk/go1.20.1".into()),
        (
            Python,
            "3.12.4",
            "y/uv/python/cpython-3.12.4",
            format!("UV_PYTHON_INSTALL_DIR=~/y/uv/python {} python uninstall 3.12.4", uv(&home)),
        ),
    ];
    for (rt, v, root, want) in cases {
        assert_eq!(command(rt, v, root), Some(want), "{at}/{root}");
    }
    assert_eq!(command(Node, "20.1.0", ".nodenv/versions/20.1.0"), None, "没有装卸载用的插件");
    put(".nodenv/plugins/node-build/bin/nodenv-uninstall");
    let nodenv = command(Node, "20.1.0", ".nodenv/versions/20.1.0");
    assert_eq!(nodenv.as_deref(), Some("~/.nodenv/bin/nodenv uninstall -f 20.1.0"));
    std::fs::remove_dir_all(home).unwrap();
}

/// 开发机上可能真的装了 uv，那时用的是它。
#[cfg(unix)]
fn uv(home: &Path) -> String {
    let exe = program("uv", Path::new("/nonexistent"), home).unwrap();
    let system = exe.parent().is_some_and(|d| std::env::split_paths(sys::BASE_PATH).any(|p| p == d));
    if system { "uv".into() } else { ui::arg(&exe, home) }
}

#[cfg(unix)]
#[test]
fn private_runtimes_belong_to_their_app_unless_put_on_path() {
    let v = Version::parse(Runtime::Node, "24.0.0").unwrap();
    let inside = |root: &str| territory(Path::new(root), Path::new("/home/u/.codamend"));
    assert_eq!(inside("/home/u/.nvm/versions/node/v20.11.0"), Some("/home/u/.nvm".into()));
    assert_eq!(inside("/home/u/.codamend/installs/node/18.0.0"), Some("/home/u/.codamend".into()));
    assert_eq!(inside("/home/u/.local/share/uv/python/cpython-3.12.4"), Some("/home/u/.local/share/uv".into()));
    assert_eq!(inside("/opt/node-18"), None);
    let shelf = |root: &str| shelf(Path::new(root)).map(|p| p.display().to_string());
    assert_eq!(shelf("/x/nvm/versions/node/v20.1.0").as_deref(), Some("/x/nvm/versions/node"));
    assert_eq!(shelf("/x/fnm/node-versions/v20.1.0/installation").as_deref(), Some("/x/fnm/node-versions"));
    assert_eq!(shelf("/opt/node-18"), None);
    for root in ["/home/u/.someapp/runtimes/node-1", "/opt/gitlab/embedded", "/home/u/.tool/node"] {
        let kind = |on_path| classify(Runtime::Node, &v, Path::new(root), place(on_path)).kind;
        assert_eq!((kind(false), kind(true)), (OwnerKind::Bundled, OwnerKind::Standalone), "{root}");
    }
    assert_eq!(at(Runtime::Node, "24.0.0", "/home/u/.local/opt/node").kind, OwnerKind::Standalone);
}

#[cfg(unix)]
#[test]
fn copies_inside_a_project_are_not_adoptable() {
    let home = crate::sys::temp_dir("owner");
    let base = home.join("work/app");
    std::fs::create_dir_all(base.join(".tools/node")).unwrap();
    std::fs::write(base.join("package.json"), "{}").unwrap();
    let v = Version::parse(Runtime::Node, "20.1.0").unwrap();
    // 临时目录本身会命中 TEMP，这里只验证项目识别的顺序不会误判为独立安装。
    let place = Place { managed: Path::new("/x"), home: &home, on_path: false, grounds: &[], installers: &[] };
    let owner = classify(Runtime::Node, &v, &base.join(".tools/node"), place);
    assert!(!owner.adoptable());
    assert_eq!(project(&base.join(".tools/node"), &home), Some(base.as_path()));
    assert_eq!(project(&base, &home), Some(base.as_path()), "根目录自己就是仓库的也算");
    std::fs::remove_dir_all(home).unwrap();
}

#[cfg(windows)]
#[test]
fn windows_inetpub_web_roots_are_not_standalone_or_adoptable() {
    let v = Version::parse(Runtime::Node, "20.11.0").unwrap();
    let home = Path::new(r"C:\Users\Alice");
    let managed = Path::new(r"C:\Users\Alice\.codamend\installs");
    for web_dir in [r"C:\inetpub\wwwroot", r"C:\inetpub\wwwroot\node", r"D:\InetPub\site\bin\node"] {
        let p = Place { managed, home, on_path: false, grounds: &[], installers: &[] };
        let o = classify(Runtime::Node, &v, Path::new(web_dir), p);
        assert_eq!(o.kind, OwnerKind::Bundled, "{web_dir} 不得归为 Standalone");
        assert!(!o.adoptable(), "{web_dir} 绝不能推荐用户或 AI 登记");
    }
}
