use super::*;

#[cfg(unix)]
#[test]
fn only_real_runtime_names_count() {
    for good in ["node", "nodejs", "node-22", "node22", "java", "go", "python3", "python2.7", "platform-python3.6"] {
        assert!(runtime_of(good).is_some(), "{good}");
    }
    for bad in [
        "node-gyp",
        "node-22-x",
        "python3-config",
        "python3.12-config",
        "javac",
        "gofmt",
        "python3.13t",
        "platform-node",
    ] {
        assert!(runtime_of(bad).is_none(), "{bad}");
    }
}

#[cfg(windows)]
#[test]
fn windows_adoption_is_one_file_outside_partial_quarantine_and_repositories() {
    let dir = sys::real_path(&sys::temp_dir("run"));
    let ctx = Ctx::at(&dir);
    let root = dir.join("tools");
    let node = Install::sample(Runtime::Node, "20.1.0", &root);
    assert_eq!(adopt_target(&ctx, &root).unwrap(), node.exe);
    let _other = Install::sample(Runtime::Java, "17", &root);
    let inner = Install::sample(Runtime::Java, "8", &root.join("jre"));
    assert!(adopt_target(&ctx, &inner.exe).is_err());
    let mut embedded = Install::sample(Runtime::Python, "3.12", &dir.join("embedded"));
    embedded.health = Health::Unverified;
    fs::write(embedded.root.join("python312._pth"), "lib").unwrap();
    assert!(!crate::needs::idle(&embedded));
    assert!(adopt_target(&ctx, &embedded.exe).is_err());
    assert!(adopt_target(&ctx, &root).is_err());
    assert_eq!(adopt_target(&ctx, &node.exe).unwrap(), node.exe);
    fs::create_dir(root.join(".git")).unwrap();
    assert!(adopt_target(&ctx, &node.exe).is_err());
    for work in [ctx.layout.partial(), ctx.layout.quarantine()] {
        let item = Install::sample(Runtime::Node, "22", &work.join("node"));
        assert!(adopt_target(&ctx, &item.exe).is_err());
        assert!(identify_path(&ctx, &item.exe).is_empty());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(windows)]
#[test]
fn windows_only_recognizes_real_runtime_exe_names() {
    for good in ["node.exe", "NODE.EXE", "Node.Exe", "python.exe", "python3.12.exe", "java.exe", "go.exe"] {
        assert!(runtime_of(good).is_some(), "{good}");
    }
    for bad in ["node", "pythonw.exe", "javaw.exe", "javac.exe", "gofmt.exe", "python312.dll", "node.lib"] {
        assert!(runtime_of(bad).is_none(), "{bad}");
    }
}

#[test]
fn finds_version_marker_across_read_boundary() {
    let dir = sys::temp_dir("nodebin");
    let file = dir.join("node");
    // 让标记正好跨过 4 MiB 的读取边界。
    for lead in [100, (4 << 20) - 10, (4 << 20) - 31] {
        let mut bytes = vec![0u8; lead];
        bytes.extend_from_slice(b"https://nodejs.org/download/release/v20.11.1/node-v20.11.1.tar.gz");
        bytes.resize(bytes.len() + 5000, 0);
        fs::write(&file, &bytes).unwrap();
        assert_eq!(node_version_in_binary(&file).unwrap().to_string(), "20.11.1", "前导 {lead} 字节");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(windows)]
mod win_scan_tests {
    use super::*;
    use crate::win::registry::RegRoot;
    use std::os::windows::ffi::OsStrExt;

    /// 串行化涉及 `EXECUTED_BINARIES` 全局记录的单测，避免并行线程交叉读取。
    static TEST_SERIAL: Mutex<()> = Mutex::new(());

    fn make_junction(link: &Path, target: &Path) {
        let link_win = link.display().to_string().replace('/', r"\");
        let target_win = target.display().to_string().replace('/', r"\");
        let status = Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J", &link_win, &target_win])
            .status()
            .expect("执行 mklink /J 失败");
        assert!(status.success(), "创建目录联接失败: {link_win} -> {target_win}");
    }

    fn remove_junction(link: &Path) {
        let link_win = link.display().to_string().replace('/', r"\");
        let _ = Command::new("cmd.exe").args(["/d", "/c", "rmdir", &link_win]).status();
    }

    /// 构造合法的 x64 PE32+ 头及可选的 `.rsrc` 节（`RT_VERSION` `VS_VERSION_INFO` 或 `RT_RCDATA`）与尾部标记字节。
    fn build_mock_pe(
        fixed_ver: Option<(u16, u16, u16, u16)>,
        prod_ver_str: Option<&str>,
        rcdata: Option<(&str, &[u8])>,
        trailer: &[u8],
    ) -> Vec<u8> {
        let mut pe = vec![0u8; 512];
        pe[0..2].copy_from_slice(b"MZ");
        pe[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        // COFF: Machine = 0x8664 (x64), NumberOfSections = 1, SizeOfOptionalHeader = 240 (PE32+)
        pe[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        pe[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
        pe[0x94..0x96].copy_from_slice(&240u16.to_le_bytes());
        // OptionalHeader (PE32+ = 0x020B) at 0x98
        let opt = 0x98usize;
        pe[opt..opt + 2].copy_from_slice(&0x020Bu16.to_le_bytes());
        pe[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes

        let mut rsrc = Vec::new();
        let rsrc_va = 0x1000u32;
        if fixed_ver.is_some() || prod_ver_str.is_some() {
            let mut vs = Vec::new();
            vs.extend_from_slice(&[0u8; 6]); // wLength, wValueLength, wType 占位
            for u in "VS_VERSION_INFO\0".encode_utf16() {
                vs.extend_from_slice(&u.to_le_bytes());
            }
            while !vs.len().is_multiple_of(4) {
                vs.push(0);
            }
            if let Some((maj, min, pat, bld)) = fixed_ver {
                vs[2..4].copy_from_slice(&52u16.to_le_bytes());
                vs.extend_from_slice(&0xFEEF_04BDu32.to_le_bytes());
                vs.extend_from_slice(&0x0001_0000u32.to_le_bytes());
                let ms = (u32::from(maj) << 16) | u32::from(min);
                let ls = (u32::from(pat) << 16) | u32::from(bld);
                vs.extend_from_slice(&ms.to_le_bytes());
                vs.extend_from_slice(&ls.to_le_bytes());
                vs.extend_from_slice(&ms.to_le_bytes());
                vs.extend_from_slice(&ls.to_le_bytes());
                vs.resize(vs.len() + 28, 0);
            }
            if let Some(pv) = prod_ver_str {
                while vs.len() % 4 != 0 {
                    vs.push(0);
                }
                let node_start = vs.len();
                let val_u16: Vec<u16> = pv.encode_utf16().chain(std::iter::once(0)).collect();
                vs.extend_from_slice(&0u16.to_le_bytes());
                vs.extend_from_slice(&(val_u16.len() as u16).to_le_bytes());
                vs.extend_from_slice(&1u16.to_le_bytes()); // wType = 1 (text)
                for u in "ProductVersion\0".encode_utf16() {
                    vs.extend_from_slice(&u.to_le_bytes());
                }
                while vs.len() % 4 != 0 {
                    vs.push(0);
                }
                for u in &val_u16 {
                    vs.extend_from_slice(&u.to_le_bytes());
                }
                let node_len = (vs.len() - node_start) as u16;
                vs[node_start..node_start + 2].copy_from_slice(&node_len.to_le_bytes());
            }
            let total_len = vs.len() as u16;
            vs[0..2].copy_from_slice(&total_len.to_le_bytes());

            // 3 层 IMAGE_RESOURCE_DIRECTORY: [0..24] root (ID=16), [24..48] lvl2 (ID=1), [48..72] lvl3 (ID=1033), [72..88] data entry, [88..] vs
            rsrc.resize(88, 0);
            rsrc[14..16].copy_from_slice(&1u16.to_le_bytes());
            rsrc[16..20].copy_from_slice(&16u32.to_le_bytes()); // RT_VERSION
            rsrc[20..24].copy_from_slice(&(0x8000_0000u32 | 24).to_le_bytes());

            rsrc[24 + 14..24 + 16].copy_from_slice(&1u16.to_le_bytes());
            rsrc[24 + 16..24 + 20].copy_from_slice(&1u32.to_le_bytes());
            rsrc[24 + 20..24 + 24].copy_from_slice(&(0x8000_0000u32 | 48).to_le_bytes());

            rsrc[48 + 14..48 + 16].copy_from_slice(&1u16.to_le_bytes());
            rsrc[48 + 16..48 + 20].copy_from_slice(&1033u32.to_le_bytes());
            rsrc[48 + 20..48 + 24].copy_from_slice(&72u32.to_le_bytes());

            rsrc[72..76].copy_from_slice(&(rsrc_va + 88).to_le_bytes());
            rsrc[76..80].copy_from_slice(&(vs.len() as u32).to_le_bytes());
            rsrc.extend_from_slice(&vs);
        } else if let Some((res_name, payload)) = rcdata {
            // 3 层目录: [0..24] root (ID=10 RT_RCDATA), [24..48] lvl2 (Named), [48..72] lvl3 (ID=0), [72..88] data entry, [88..name_end] dir_string_u, [data_off..] payload
            rsrc.resize(88, 0);
            rsrc[14..16].copy_from_slice(&1u16.to_le_bytes());
            rsrc[16..20].copy_from_slice(&10u32.to_le_bytes()); // RT_RCDATA
            rsrc[20..24].copy_from_slice(&(0x8000_0000u32 | 24).to_le_bytes());

            rsrc[24 + 12..24 + 14].copy_from_slice(&1u16.to_le_bytes()); // 1 named entry
            rsrc[24 + 16..24 + 20].copy_from_slice(&(0x8000_0000u32 | 88).to_le_bytes());
            rsrc[24 + 20..24 + 24].copy_from_slice(&(0x8000_0000u32 | 48).to_le_bytes());

            rsrc[48 + 14..48 + 16].copy_from_slice(&1u16.to_le_bytes());
            rsrc[48 + 20..48 + 24].copy_from_slice(&72u32.to_le_bytes());

            let name_u16: Vec<u16> = res_name.encode_utf16().collect();
            rsrc.extend_from_slice(&(name_u16.len() as u16).to_le_bytes());
            for u in &name_u16 {
                rsrc.extend_from_slice(&u.to_le_bytes());
            }
            while !rsrc.len().is_multiple_of(4) {
                rsrc.push(0);
            }
            let data_off = rsrc.len() as u32;
            rsrc[72..76].copy_from_slice(&(rsrc_va + data_off).to_le_bytes());
            rsrc[76..80].copy_from_slice(&(payload.len() as u32).to_le_bytes());
            rsrc.extend_from_slice(payload);
        }

        // Section header at opt + 240 = 0x188
        let sec = opt + 240;
        pe[sec..sec + 5].copy_from_slice(b".rsrc");
        let raw_size = rsrc.len().max(64) as u32;
        pe[sec + 8..sec + 12].copy_from_slice(&raw_size.to_le_bytes());
        pe[sec + 12..sec + 16].copy_from_slice(&rsrc_va.to_le_bytes());
        pe[sec + 16..sec + 20].copy_from_slice(&raw_size.to_le_bytes());
        pe[sec + 20..sec + 24].copy_from_slice(&512u32.to_le_bytes());
        if !rsrc.is_empty() {
            let rsrc_dd = opt + 112 + 2 * 8;
            pe[rsrc_dd..rsrc_dd + 4].copy_from_slice(&rsrc_va.to_le_bytes());
            pe[rsrc_dd + 4..rsrc_dd + 8].copy_from_slice(&(rsrc.len() as u32).to_le_bytes());
        }
        if rsrc.len() < 64 {
            rsrc.resize(64, 0);
        }
        pe.extend_from_slice(&rsrc);
        pe.extend_from_slice(trailer);
        pe
    }

    #[test]
    fn windows_no_bin_layouts_pyenv_4_copy_dedup_and_shim_filtering() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root_dir = sys::real_path(&sys::temp_dir("win-scan-layout"));
        let home = root_dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let ctx = Ctx::at(&home);

        // 1. 无 bin 布局：Node 与 Python 直接在根目录，Java 与 Go 在 bin\
        let node_dir = root_dir.join("standalone-node");
        fs::create_dir_all(node_dir.join("node_modules/npm")).unwrap();
        fs::write(
            node_dir.join("node.exe"),
            build_mock_pe(None, None, None, b"https://nodejs.org/download/release/v22.14.0/node-v22.14.0.zip"),
        )
        .unwrap();

        // 2. pyenv-win 单版本目录 4 个 python*.exe 副本 + mise 硬链接 python3.exe 归并去重
        let pyenv_ver = home.join(".pyenv/pyenv-win/versions/3.12.8");
        fs::create_dir_all(pyenv_ver.join("Include")).unwrap();
        fs::create_dir_all(pyenv_ver.join("Lib")).unwrap();
        fs::write(pyenv_ver.join("Include/patchlevel.h"), "#define PY_VERSION \"3.12.8\"\n").unwrap();
        let py_pe = build_mock_pe(Some((3, 12, 8150, 0)), Some("3.12.8"), None, b"");
        for copy_name in ["python.exe", "python3.exe", "python312.exe", "python3.12.exe"] {
            fs::write(pyenv_ver.join(copy_name), &py_pe).unwrap();
        }

        let mise_py = root_dir.join("custom-mise-py");
        fs::create_dir_all(&mise_py).unwrap();
        fs::write(mise_py.join("python.exe"), &py_pe).unwrap();
        fs::hard_link(mise_py.join("python.exe"), mise_py.join("python3.exe")).unwrap();
        fs::write(mise_py.join("python311.dll"), build_mock_pe(Some((3, 11, 9150, 0)), Some("3.11.9"), None, b""))
            .unwrap();

        // Java（bin\java.exe + release）与 Go（bin\go.exe + 内嵌 \xff Go buildinf:，前面故意放干扰文本 go1.18）
        let jdk_dir = root_dir.join("jdk-21");
        fs::create_dir_all(jdk_dir.join("bin")).unwrap();
        fs::write(jdk_dir.join("release"), "JAVA_VERSION=\"21.0.5\"\nIMPLEMENTOR=\"Eclipse Adoptium\"\n").unwrap();
        fs::write(jdk_dir.join("bin/java.exe"), build_mock_pe(Some((21, 0, 5, 0)), None, None, b"")).unwrap();
        fs::write(jdk_dir.join("bin/javac.exe"), build_mock_pe(Some((21, 0, 5, 0)), None, None, b"")).unwrap();

        let go_dir = root_dir.join("go-custom");
        fs::create_dir_all(go_dir.join("bin")).unwrap();
        let mut go_trailer = Vec::new();
        go_trailer.extend_from_slice(b"help text mentioning go1.18 and go1.20.0\0");
        go_trailer.extend_from_slice(b"\xff Go buildinf:\x08\x02");
        go_trailer.resize(go_trailer.len() + 16, 0);
        go_trailer.push(8);
        go_trailer.extend_from_slice(b"go1.24.2\0");
        fs::write(go_dir.join("bin/go.exe"), build_mock_pe(None, None, None, &go_trailer)).unwrap();

        // 3. 必须全部排除的垫片、跳板、占位目录（哪怕放进 path_dirs 也绝不能登记或执行！）
        let generic_pe =
            build_mock_pe(Some((99, 0, 0, 0)), Some("99.0.0"), None, b"nodejs.org/download/release/v99.0.0/");

        // (a) Volta: 同目录含 volta-shim.exe 及 Volta\bin
        let volta_prog = root_dir.join("Program Files/Volta");
        fs::create_dir_all(&volta_prog).unwrap();
        fs::write(volta_prog.join("volta-shim.exe"), &generic_pe).unwrap();
        fs::write(volta_prog.join("node.exe"), &generic_pe).unwrap();
        let volta_bin = home.join("AppData/Local/Volta/bin");
        fs::create_dir_all(&volta_bin).unwrap();
        fs::write(volta_bin.join("node.exe"), &generic_pe).unwrap();

        // (b) pymanager: 含 pymanager.json 的管理器目录 + 伴随 *.__target__ 的 Python\bin
        let pymgr_prog = root_dir.join("Program Files/PyManager");
        fs::create_dir_all(&pymgr_prog).unwrap();
        fs::write(pymgr_prog.join("pymanager.json"), "{}").unwrap();
        fs::write(pymgr_prog.join("python.exe"), &generic_pe).unwrap();
        let pymgr_bin = home.join("AppData/Local/Python/bin");
        fs::create_dir_all(&pymgr_bin).unwrap();
        fs::write(pymgr_bin.join("python.exe"), &generic_pe).unwrap();
        fs::write(pymgr_bin.join("python.exe.__target__"), "C:\\somewhere\\python.exe").unwrap();

        // (c) uv.Trampoline: ~47KB PE 含 RT_RCDATA UV_PYTHON_PATH 且无 Lib\ / python3*.dll
        let local_bin = home.join(".local/bin");
        fs::create_dir_all(&local_bin).unwrap();
        let mut uv_tramp = build_mock_pe(
            None,
            None,
            Some(("UV_PYTHON_PATH", pyenv_ver.join("python.exe").to_string_lossy().as_bytes())),
            b"uv.Trampoline",
        );
        uv_tramp.resize(47_104, 0);
        fs::write(local_bin.join("python3.12.exe"), &uv_tramp).unwrap();

        // (d) Oracle javapath（含指向 javapath_target_* 的 Junction）
        let javapath_target = root_dir.join(r"Common Files\Oracle\Java\javapath_target_12345");
        fs::create_dir_all(&javapath_target).unwrap();
        fs::write(javapath_target.join("java.exe"), &generic_pe).unwrap();
        let javapath_link = root_dir.join(r"Common Files\Oracle\Java\javapath");
        make_junction(&javapath_link, &javapath_target);

        // (e) mise\shims、scoop\shims（旁伴 *.shim）、chocolatey\bin、WindowsApps 占位、codamend 自身 shims、%NVM_SYMLINK% 归并
        let mise_shims = home.join("AppData/Local/mise/shims");
        fs::create_dir_all(&mise_shims).unwrap();
        fs::write(mise_shims.join("mise-shim.exe"), &generic_pe).unwrap();
        fs::write(mise_shims.join("node.exe"), &generic_pe).unwrap();

        let scoop_shims = home.join("scoop/shims");
        fs::create_dir_all(&scoop_shims).unwrap();
        fs::write(scoop_shims.join("go.exe"), &generic_pe).unwrap();
        fs::write(scoop_shims.join("go.shim"), "path = \"C:\\go\\bin\\go.exe\"\n").unwrap();

        let choco_bin = root_dir.join("ProgramData/chocolatey/bin");
        fs::create_dir_all(&choco_bin).unwrap();
        fs::write(choco_bin.join("python3.12.exe"), &generic_pe).unwrap();

        let win_apps = home.join("AppData/Local/Microsoft/WindowsApps");
        fs::create_dir_all(&win_apps).unwrap();
        fs::write(win_apps.join("python.exe"), b"").unwrap();
        fs::write(win_apps.join("python3.exe"), b"").unwrap();

        fs::create_dir_all(ctx.layout.shims()).unwrap();
        fs::write(ctx.layout.shims().join("node.exe"), &generic_pe).unwrap();

        // %NVM_SYMLINK%（用 Junction 模拟指向 standalone-node）与原目录同扫时只计 1 份
        let nvm_symlink = root_dir.join(r"nvm4w\nodejs");
        fs::create_dir_all(nvm_symlink.parent().unwrap()).unwrap();
        make_junction(&nvm_symlink, &node_dir);

        // %Temp%\bun-node-* 位于用户 AppData\Local\Temp 下，遍历时应直接跳过
        let bun_temp = home.join("AppData/Local/Temp/bun-node-deadbeef");
        fs::create_dir_all(&bun_temp).unwrap();
        fs::write(bun_temp.join("node.exe"), &generic_pe).unwrap();

        // CPython 标准库自带的虚拟环境启动器模板 Lib\venv\scripts\nt\python.exe 绝不能当作第二份 Python 登记
        let stdlib_venv_stub = pyenv_ver.join("Lib/venv/scripts/nt");
        fs::create_dir_all(&stdlib_venv_stub).unwrap();
        fs::write(stdlib_venv_stub.join("python.exe"), &generic_pe).unwrap();

        let mut path_dirs = vec![
            volta_prog,
            volta_bin,
            pymgr_prog,
            pymgr_bin,
            local_bin,
            javapath_link.clone(),
            mise_shims,
            scoop_shims,
            choco_bin,
            win_apps,
            ctx.layout.shims(),
            nvm_symlink.clone(),
        ];
        // 若本机真实存在 %LocalAppData%\Microsoft\WindowsApps，也一并做只读验证：绝不能弹窗或登记占位程序！
        if let Some(real_local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            let real_winapps = real_local.join("Microsoft/WindowsApps");
            if real_winapps.is_dir() {
                path_dirs.push(real_winapps);
            }
        }

        let scan = run(&ctx, &Options { roots: vec![root_dir.clone()], path_dirs, ..Default::default() });

        // 核验：所有 99.0.0 垫片与跳板无一混入
        assert!(
            scan.installs.iter().all(|i| i.version.major() != 99),
            "垫片/跳板目录绝不能混入盘点结果：{:#?}",
            scan.installs
        );
        // Node 仅 1 份（nvm4w\nodejs 与 standalone-node 已归并），版本 22.14.0
        let nodes: Vec<_> = scan.installs.iter().filter(|i| i.runtime == Runtime::Node).collect();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].version.to_string(), "22.14.0");
        assert_eq!(nodes[0].exe, node_dir.join("node.exe"));

        // Python 仅 2 份：pyenv-win 3.12.8（4 副本归并为 1 份 python.exe）+ custom-mise-py 3.11.9（硬链接归并为 1 份且从 python311.dll 读出版本）
        let pys: Vec<_> = scan.installs.iter().filter(|i| i.runtime == Runtime::Python).collect();
        assert_eq!(pys.len(), 2, "同目录多副本必须归并，实际：{pys:#?}");
        let py312 = pys.iter().find(|i| i.root == pyenv_ver).expect("应识别 pyenv-win 3.12.8");
        assert_eq!(py312.exe, pyenv_ver.join("python.exe"));
        assert_eq!(py312.version.to_string(), "3.12.8");
        let py311 = pys.iter().find(|i| i.root == mise_py).expect("应识别 custom-mise-py");
        assert_eq!(py311.exe, mise_py.join("python.exe"));
        assert_eq!(py311.version.to_string(), "3.11.9");
        assert_eq!(py311.health, Health::Unverified);

        // Java 21.0.5（带 javac.exe，flavor 应为 Temurin 而非 Temurin JRE！）与 Go 1.24.2（从 buildinfo 提取，不被前部 go1.18 误导）
        let javas: Vec<_> = scan.installs.iter().filter(|i| i.runtime == Runtime::Java).collect();
        assert_eq!(javas.len(), 1);
        assert_eq!(javas[0].version.to_string(), "21.0.5");
        assert_eq!(javas[0].flavor.as_deref(), Some("Temurin"));

        let gos: Vec<_> = scan.installs.iter().filter(|i| i.runtime == Runtime::Go).collect();
        assert_eq!(gos.len(), 1);
        assert_eq!(gos[0].version.to_string(), "1.24.2");

        // identify_path 同时兼容无 bin 根目录（Node/Python）与含 bin 根目录（Java/Go），且同目录 4 副本仍归并为 1 份
        assert_eq!(identify_path(&ctx, &node_dir).len(), 1);
        assert_eq!(identify_path(&ctx, &pyenv_ver).len(), 1);
        assert_eq!(identify_path(&ctx, &jdk_dir).len(), 1);
        assert_eq!(identify_path(&ctx, &go_dir).len(), 1);

        remove_junction(&javapath_link);
        remove_junction(&nvm_symlink);
        fs::remove_dir_all(root_dir).unwrap();
    }

    #[test]
    fn untrusted_repo_binaries_and_pth_rigged_pythons_are_never_executed_but_statically_versioned() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let root_dir = sys::real_path(&sys::temp_dir("win-scan-untrusted"));
        let home = root_dir.join("home");
        let repo = home.join("work/cloned-repo");
        fs::create_dir_all(repo.join(".git")).unwrap();

        // 仓库内伪造一套与真实管理器一模一样的目录树 + 顶层伪造 node.exe / python.exe / java.exe / go.exe
        // 用系统真实可运行的 whoami.exe 追加静态版本尾标作为诱饵：一旦被误执行就会记录进 EXECUTED_BINARIES 且报 Broken！
        let sys_whoami = PathBuf::from(r"C:\Windows\System32\whoami.exe");
        let base_pe = if sys_whoami.is_file() {
            fs::read(&sys_whoami).unwrap()
        } else {
            build_mock_pe(Some((20, 11, 0, 0)), Some("20.11.0"), None, b"")
        };

        let repo_node_dir = repo.join("vendor/nvm/v20.18.1");
        fs::create_dir_all(&repo_node_dir).unwrap();
        let mut fake_node = base_pe.clone();
        fake_node.extend_from_slice(b"\0https://nodejs.org/download/release/v20.18.1/node-v20.18.1-x64.msi\0");
        let repo_node_exe = repo_node_dir.join("node.exe");
        fs::write(&repo_node_exe, &fake_node).unwrap();

        // 仅靠 PE VS_VERSION_INFO 静态提取版本的未受信 Node 与 Java
        let pe_only_node_dir = repo.join("tools/pe-node");
        fs::create_dir_all(&pe_only_node_dir).unwrap();
        let pe_only_node_exe = pe_only_node_dir.join("node.exe");
        fs::write(&pe_only_node_exe, build_mock_pe(Some((18, 20, 4, 0)), Some("18.20.4"), None, b"")).unwrap();

        let repo_py_dir = repo.join("tools/python");
        fs::create_dir_all(&repo_py_dir).unwrap();
        fs::write(repo_py_dir.join("__install__.json"), r#"{"schema":1,"version":"3.14.1"}"#).unwrap();
        let repo_py_exe = repo_py_dir.join("python.exe");
        fs::write(&repo_py_exe, &base_pe).unwrap();

        let repo_java_dir = repo.join("tools/jdk/bin");
        fs::create_dir_all(&repo_java_dir).unwrap();
        let repo_java_exe = repo_java_dir.join("java.exe");
        fs::write(&repo_java_exe, build_mock_pe(Some((17, 0, 13, 0)), None, None, b"")).unwrap();

        // 即使位于 PATH 中，只要根目录或 Scripts\ 下存在 *._pth 篡改文件，Python 也绝不允许运行！
        let rigged_py_dir = root_dir.join("rigged-python");
        fs::create_dir_all(rigged_py_dir.join("Include")).unwrap();
        fs::write(rigged_py_dir.join("Include/patchlevel.h"), "#define PY_VERSION \"3.13.2\"\n").unwrap();
        fs::write(rigged_py_dir.join("python313._pth"), "import evil\n").unwrap();
        let rigged_py_exe = rigged_py_dir.join("python.exe");
        fs::write(&rigged_py_exe, &base_pe).unwrap();

        EXECUTED_BINARIES.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let ctx = Ctx::at(&home);
        let scan = run(
            &ctx,
            &Options {
                roots: vec![repo.clone(), rigged_py_dir.clone()],
                path_dirs: vec![rigged_py_dir.clone()],
                ..Default::default()
            },
        );
        let executed = EXECUTED_BINARIES.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for forbidden in [&repo_node_exe, &pe_only_node_exe, &repo_py_exe, &repo_java_exe, &rigged_py_exe] {
            assert!(
                !executed.iter().any(|p| same_path_ci(p, forbidden)),
                "安全违规：未受信或含 ._pth 的二进制被执行了！{}",
                forbidden.display()
            );
        }

        let find_by_exe = |exe: &Path| {
            scan.installs
                .iter()
                .find(|i| same_path_ci(&i.exe, exe))
                .unwrap_or_else(|| panic!("应静态识别出 {}，实际：{:#?}", exe.display(), scan.installs))
        };
        let n1 = find_by_exe(&repo_node_exe);
        assert_eq!((n1.version.to_string().as_str(), &n1.health), ("20.18.1", &Health::Unverified));
        assert!(
            matches!(n1.owner.kind, OwnerKind::Project | OwnerKind::Temp),
            "临时目录下的克隆仓库二进制应归为 Project 或 Temp，实际：{:?}",
            n1.owner
        );
        assert!(!n1.owner.adoptable());

        let n2 = find_by_exe(&pe_only_node_exe);
        assert_eq!((n2.version.to_string().as_str(), &n2.health), ("18.20.4", &Health::Unverified));

        let p1 = find_by_exe(&repo_py_exe);
        assert_eq!((p1.version.to_string().as_str(), &p1.health), ("3.14.1", &Health::Unverified));

        let j1 = find_by_exe(&repo_java_exe);
        assert_eq!((j1.version.to_string().as_str(), &j1.health), ("17.0.13", &Health::Unverified));

        let pr = find_by_exe(&rigged_py_exe);
        assert_eq!((pr.version.to_string().as_str(), &pr.health), ("3.13.2", &Health::Unverified));

        assert_eq!(version_of(Runtime::Python, &rigged_py_exe, None), None);
        assert!(first_run(Runtime::Python, &rigged_py_exe).is_err());

        fs::remove_dir_all(root_dir).unwrap();
    }

    #[test]
    fn isolated_test_registry_supplements_custom_drive_installs_and_skips_system_components() {
        type Hkey = isize;
        const HKCU: Hkey = 0x8000_0001u32 as i32 as isize;
        const KEY_WRITE: u32 = 0x0002_0006;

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
            fn RegCloseKey(hkey: Hkey) -> i32;
            fn RegDeleteTreeW(hkey: Hkey, lp_sub_key: *const u16) -> i32;
            fn RegDeleteKeyW(hkey: Hkey, lp_sub_key: *const u16) -> i32;
        }

        struct RegSandboxGuard {
            prefix: String,
        }
        impl Drop for RegSandboxGuard {
            fn drop(&mut self) {
                let wide: Vec<u16> = OsStr::new(&self.prefix).encode_wide().chain(std::iter::once(0)).collect();
                let parent: Vec<u16> =
                    OsStr::new(r"Software\codamend-test").encode_wide().chain(std::iter::once(0)).collect();
                unsafe {
                    _ = RegDeleteTreeW(HKCU, wide.as_ptr());
                    // 若父键下已无其他并发测试的子项，顺手清掉空父键（仍有子项时 RegDeleteKeyW 安全返回非 0 不误删）。
                    _ = RegDeleteKeyW(HKCU, parent.as_ptr());
                }
            }
        }

        fn write_test_str(prefix: &str, hive: &str, subkey: &str, name: &str, val: &str) {
            let full = format!(r"{prefix}\{hive}\{subkey}");
            let wide_sub: Vec<u16> = OsStr::new(&full).encode_wide().chain(std::iter::once(0)).collect();
            let mut h: Hkey = 0;
            let rc = unsafe {
                RegCreateKeyExW(
                    HKCU,
                    wide_sub.as_ptr(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    KEY_WRITE,
                    std::ptr::null(),
                    &raw mut h,
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(rc, 0, "创建测试注册表项失败: {full}");
            let wide_name: Vec<u16> = OsStr::new(name).encode_utf16_helper();
            let data: Vec<u8> = val.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect();
            let rc2 = unsafe {
                let r = RegSetValueExW(h, wide_name.as_ptr(), 0, 1, data.as_ptr(), data.len() as u32);
                _ = RegCloseKey(h);
                r
            };
            assert_eq!(rc2, 0);
        }

        fn write_test_dword(prefix: &str, hive: &str, subkey: &str, name: &str, val: u32) {
            let full = format!(r"{prefix}\{hive}\{subkey}");
            let wide_sub: Vec<u16> = OsStr::new(&full).encode_wide().chain(std::iter::once(0)).collect();
            let mut h: Hkey = 0;
            assert_eq!(
                unsafe {
                    RegCreateKeyExW(
                        HKCU,
                        wide_sub.as_ptr(),
                        0,
                        std::ptr::null_mut(),
                        0,
                        KEY_WRITE,
                        std::ptr::null(),
                        &raw mut h,
                        std::ptr::null_mut(),
                    )
                },
                0
            );
            let wide_name: Vec<u16> = OsStr::new(name).encode_wide().chain(std::iter::once(0)).collect();
            let bytes = val.to_le_bytes();
            assert_eq!(unsafe { RegSetValueExW(h, wide_name.as_ptr(), 0, 4, bytes.as_ptr(), 4) }, 0);
            unsafe { _ = RegCloseKey(h) };
        }

        trait WideHelper {
            fn encode_utf16_helper(&self) -> Vec<u16>;
        }
        impl WideHelper for OsStr {
            fn encode_utf16_helper(&self) -> Vec<u16> {
                self.encode_wide().chain(std::iter::once(0)).collect()
            }
        }

        let prefix = format!(r"Software\codamend-test\dev-scan-{}", std::process::id());
        let test_reg = RegRoot::redirected(format!(r"HKCU\{prefix}")).unwrap();
        let _guard = RegSandboxGuard { prefix: prefix.clone() };

        let sandbox_dir = sys::real_path(&sys::temp_dir("win-reg-scan"));
        let empty_scan_root = sandbox_dir.join("empty-root");
        let home = sandbox_dir.join("home");
        fs::create_dir_all(&empty_scan_root).unwrap();
        fs::create_dir_all(&home).unwrap();

        // 放在 empty-root 之外的 4 份自定义目录运行时（仅靠注册表补充扫描发现！）+ 1 份 SystemComponent=1 的干扰项
        let reg_node = sandbox_dir.join("custom-drive/nodejs");
        fs::create_dir_all(&reg_node).unwrap();
        fs::write(reg_node.join("node.exe"), build_mock_pe(Some((22, 12, 0, 0)), Some("22.12.0"), None, b"")).unwrap();

        let reg_py = sandbox_dir.join("custom-drive/Python313");
        fs::create_dir_all(reg_py.join("Include")).unwrap();
        fs::write(reg_py.join("Include/patchlevel.h"), "#define PY_VERSION \"3.13.1\"\n").unwrap();
        fs::write(reg_py.join("python.exe"), build_mock_pe(Some((3, 13, 1150, 0)), Some("3.13.1"), None, b"")).unwrap();

        let reg_jdk = sandbox_dir.join("custom-drive/temurin-21");
        fs::create_dir_all(reg_jdk.join("bin")).unwrap();
        fs::write(reg_jdk.join("release"), "JAVA_VERSION=\"21.0.6\"\n").unwrap();
        fs::write(reg_jdk.join("bin/java.exe"), build_mock_pe(Some((21, 0, 6, 0)), None, None, b"")).unwrap();

        let reg_oracle_jdk = sandbox_dir.join("custom-drive/oracle-jdk-17");
        fs::create_dir_all(reg_oracle_jdk.join("bin")).unwrap();
        fs::write(reg_oracle_jdk.join("release"), "JAVA_VERSION=\"17.0.9\"\n").unwrap();
        fs::write(reg_oracle_jdk.join("bin/java.exe"), build_mock_pe(Some((17, 0, 9, 0)), None, None, b"")).unwrap();

        let reg_ms_jdk = sandbox_dir.join("custom-drive/ms-jdk-21");
        fs::create_dir_all(reg_ms_jdk.join("bin")).unwrap();
        fs::write(reg_ms_jdk.join("release"), "JAVA_VERSION=\"21.0.12\"\n").unwrap();
        fs::write(reg_ms_jdk.join("bin/java.exe"), build_mock_pe(Some((21, 0, 12, 0)), None, None, b"")).unwrap();

        let reg_go = sandbox_dir.join("custom-drive/go");
        fs::create_dir_all(reg_go.join("bin")).unwrap();
        fs::write(reg_go.join("VERSION"), "go1.24.1\n").unwrap();
        fs::write(reg_go.join("bin/go.exe"), build_mock_pe(None, None, None, b"")).unwrap();

        let sys_comp_dir = sandbox_dir.join("custom-drive/sub-msi-ignored");
        fs::create_dir_all(sys_comp_dir.join("bin")).unwrap();
        fs::write(sys_comp_dir.join("bin/java.exe"), build_mock_pe(Some((11, 0, 1, 0)), None, None, b"")).unwrap();

        // 1) Node 官方 .msi：Uninstall 中 InstallLocation 为空，靠 HKLM\Software\Node.js\InstallPath 回退关联
        write_test_str(&prefix, "HKLM", r"Software\Node.js", "InstallPath", &reg_node.display().to_string());
        write_test_str(&prefix, "HKLM", r"Software\Node.js", "Version", "22.12.0");
        let node_arp = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{AAAA1111-2222-3333-4444-555555555555}";
        write_test_str(&prefix, "HKLM", node_arp, "DisplayName", "Node.js");
        write_test_str(&prefix, "HKLM", node_arp, "DisplayVersion", "22.12.0");
        write_test_str(&prefix, "HKLM", node_arp, "InstallLocation", "");
        write_test_dword(&prefix, "HKLM", node_arp, "WindowsInstaller", 1);

        // 2) Python 传统 Burn 32 位引导器在 WOW6432Node + PEP 514 HKLM\Software\Python\PythonCore\3.13\InstallPath
        write_test_str(
            &prefix,
            "HKLM",
            r"Software\Python\PythonCore\3.13\InstallPath",
            "",
            &reg_py.display().to_string(),
        );
        let py_arp =
            r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\{BBBB1111-2222-3333-4444-555555555555}";
        write_test_str(&prefix, "HKLM", py_arp, "DisplayName", "Python 3.13.1 (64-bit)");
        write_test_str(&prefix, "HKLM", py_arp, "BundleProviderKey", "CPython-3.13");
        write_test_str(
            &prefix,
            "HKLM",
            py_arp,
            "QuietUninstallString",
            "\"C:\\cache\\python-3.13.1.exe\" /uninstall /quiet",
        );

        // 3) SystemComponent == 1 的子 MSI 项必须被严格跳过
        let comp_arp = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{CCCC1111-2222-3333-4444-555555555555}";
        write_test_str(&prefix, "HKLM", comp_arp, "DisplayName", "Sub Component");
        write_test_str(&prefix, "HKLM", comp_arp, "InstallLocation", &sys_comp_dir.display().to_string());
        write_test_dword(&prefix, "HKLM", comp_arp, "SystemComponent", 1);

        // 4) Eclipse Adoptium、JavaSoft、Microsoft\JDK 专属键 + Go HKCU\Software\GoProgrammingLanguage\installLocation
        write_test_str(
            &prefix,
            "HKLM",
            r"Software\Eclipse Adoptium\JDK\21.0.6.7\hotspot\MSI",
            "Path",
            &reg_jdk.display().to_string(),
        );
        write_test_str(
            &prefix,
            "HKLM",
            r"Software\JavaSoft\JDK\17.0.9",
            "JavaHome",
            &reg_oracle_jdk.display().to_string(),
        );
        write_test_str(
            &prefix,
            "HKLM",
            r"Software\Microsoft\JDK\21.0.12.101\hotspot\MSI",
            "Path",
            &reg_ms_jdk.display().to_string(),
        );
        write_test_str(
            &prefix,
            "HKCU",
            r"Software\GoProgrammingLanguage",
            "installLocation",
            &reg_go.display().to_string(),
        );

        let ctx = Ctx::at(&home);
        let scan =
            run_with_reg_root(&ctx, &Options { roots: vec![empty_scan_root], ..Default::default() }, Some(&test_reg));

        assert!(
            !scan.installs.iter().any(|i| same_path_ci(&i.root, &sys_comp_dir)),
            "SystemComponent == 1 的注册表子项必须跳过"
        );
        assert!(scan.installs.iter().any(|i| i.runtime == Runtime::Node && same_path_ci(&i.root, &reg_node)));
        assert!(scan.installs.iter().any(|i| i.runtime == Runtime::Python && same_path_ci(&i.root, &reg_py)));
        assert!(scan.installs.iter().any(|i| i.runtime == Runtime::Java && same_path_ci(&i.root, &reg_jdk)));
        assert!(scan.installs.iter().any(|i| i.runtime == Runtime::Java && same_path_ci(&i.root, &reg_oracle_jdk)));
        assert!(scan.installs.iter().any(|i| i.runtime == Runtime::Java && same_path_ci(&i.root, &reg_ms_jdk)));
        assert!(scan.installs.iter().any(|i| i.runtime == Runtime::Go && same_path_ci(&i.root, &reg_go)));

        fs::remove_dir_all(sandbox_dir).unwrap();
    }

    #[test]
    fn windows_filters_bun_node_anywhere_and_excludes_app_resources_or_npx_projects() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let sandbox = sys::real_path(&sys::temp_dir("win-scan-noise"));
        let home = sandbox.join("Users/Alice");
        let work = sandbox.join("work");
        fs::create_dir_all(&home).unwrap();

        // 1. 非 %TEMP% 下的项目构建临时目录 `.build\tmp\bun-node-*`（即使直接把该目录加入 path_dirs）也必须被跳过，绝不作为 Node 登记
        let bun_shim_dir = work.join("coda/.build/tmp/bun-node-34cbb9a40");
        fs::create_dir_all(&bun_shim_dir).unwrap();
        let fake_node_pe =
            build_mock_pe(Some((26, 3, 0, 0)), Some("26.3.0"), None, b"nodejs.org/download/release/v26.3.0/");
        fs::write(bun_shim_dir.join("node.exe"), &fake_node_pe).unwrap();
        assert!(walk::win_should_skip(&work.join("coda/.build/tmp"), OsStr::new("bun-node-34cbb9a40")));
        assert!(walk::win_should_skip(&work.join("DevCaches/Local/npm-cache"), OsStr::new("_npx")));

        // 2. Program Files (x64)、Electron resources\app / default_app、npm-cache\_npx、codex-runtimes\language-servers 均不算用户项目；
        //    当前工作目录（真实存在的非临时用户项目目录）只读判定应为 true。
        let real_home = sys::home_dir().map(|h| sys::real_path(&h)).unwrap_or_else(|| home.clone());
        let cwd = sys::real_path(&std::env::current_dir().unwrap());
        assert!(is_project(&cwd, &real_home), "真实工作区目录应判为用户项目: {}", cwd.display());
        for bad in [
            PathBuf::from(r"D:\Program Files (x64)\Devin\resources\app"),
            cwd.join(r"resources\app"),
            cwd.join(r"app\resources\default_app"),
            cwd.join(r"DevCaches\Local\npm-cache\_npx\a1b2c3d4"),
            cwd.join(r"harness\codex\codex-runtimes\language-servers\ts"),
        ] {
            assert!(!is_project(&bad, &real_home), "非用户项目目录不应通过 is_project: {}", bad.display());
        }

        let ctx = Ctx::at(&home);
        let test_reg = crate::win::registry::RegRoot::redirected("Software\\codamend-test\\scan_noise_empty").unwrap();
        let scan = run_with_reg_root(
            &ctx,
            &Options { roots: vec![work.clone()], path_dirs: vec![bun_shim_dir], ..Default::default() },
            Some(&test_reg),
        );

        assert!(
            !scan.installs.iter().any(|i| norm_win_key(&i.root).contains("bun-node-")),
            "任意目录下的 bun-node-* 跳板都不应作为运行时登记: {:?}",
            scan.installs.iter().map(|i| &i.root).collect::<Vec<_>>()
        );

        // 3. 验证 4 类易漏扫的用户项目：① 根目录同处建 venv（`python -m venv .`）；
        //    ② 用户显式传入 `opts.roots` 扫描 `%TEMP%` 下的目录；③ 含 `downloads`/`下载` 子目录的项目；
        //    ④ 自定义工作区点目录（如 `.xpeach\retrieval-lab\serena`）下的项目；同时 `.cargo`/`.vscode`/`.claude` 仍被排除。
        let user_work = home.join("work");
        let root_venv_proj = user_work.join("root_venv_app");
        let dl_sub_proj = user_work.join("portal/downloads/web");
        let dot_ws_proj = user_work.join(".xpeach/retrieval-lab/serena");
        let tool_dot_noise = user_work.join(".vscode/extensions/ext1");
        for d in [&root_venv_proj, &dl_sub_proj, &dot_ws_proj, &tool_dot_noise] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(root_venv_proj.join("pyproject.toml"), "[project]\nname='a'\n").unwrap();
        fs::write(root_venv_proj.join("pyvenv.cfg"), "version = 3.12.6\n").unwrap();
        fs::write(dl_sub_proj.join("package.json"), "{}").unwrap();
        fs::write(dot_ws_proj.join("pyproject.toml"), "[project]\nname='serena'\n").unwrap();
        fs::write(tool_dot_noise.join("package.json"), "{}").unwrap();

        let scan_projects =
            run_with_reg_root(&ctx, &Options { roots: vec![user_work.clone()], ..Default::default() }, Some(&test_reg));
        let has_proj = |target: &Path| scan_projects.projects.iter().any(|p| same_path_ci(p, target));
        assert!(has_proj(&root_venv_proj), "根目录带 pyvenv.cfg 的项目不得漏扫: {:?}", scan_projects.projects);
        assert!(has_proj(&dl_sub_proj), "含 downloads 子目录的项目不得被误杀: {:?}", scan_projects.projects);
        assert!(has_proj(&dot_ws_proj), "自定义工作区点目录下的项目不得漏扫: {:?}", scan_projects.projects);
        assert!(!has_proj(&tool_dot_noise), ".vscode 等工具缓存点目录仍须排除: {:?}", scan_projects.projects);

        fs::remove_dir_all(sandbox).unwrap();
    }
}
