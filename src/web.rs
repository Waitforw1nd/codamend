//! 网页版：`codamend open`。
//!
//! 只听本机的回环地址，每次启动换一个猜不出来的令牌，没有令牌什么都拿不到，也什么都做不了。
//! 令牌放在网址的 `#` 后面，不会随请求发出去；网页里的每个请求都要在请求头里带上它，别的网站带不了。
//!
//! 网页只负责显示和转达。要动手的事都交给命令行版的自己去做，两边的检查、记账和撤销是同一套。

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    agents,
    clean::Used,
    cli, doctor,
    journal::{Journal, Status, Step},
    model::{Health, Install, Owner, OwnerKind, Runtime},
    needs::{self, Gap, Miss},
    overview::{self, Overview, Part},
    probe::Vars,
    scan, shim,
    state::{self, Ctx},
    sys, ui,
};

/// 平时用这个端口，经 SSH 转发时网址不会变；被占用就换一个。
const PORT: u16 = 26321;
/// 没有新消息时，一次询问最多等这么久。
const WAIT: Duration = Duration::from_secs(20);
/// 网页说要关之后再等一会儿：刷新页面也会先说一声。
const GRACE: Duration = Duration::from_secs(8);
/// 这么久没有网页来过，就自己结束。
const IDLE: Duration = Duration::from_secs(2 * 3600);
/// 刚量过大小的，不必再量一遍。
const FRESH: u64 = 10 * 60;

const PAGE: &[(&str, &str, &str)] = &[
    ("/", "text/html", include_str!("../web/index.html")),
    ("/app.css", "text/css", include_str!("../web/app.css")),
    ("/app.js", "text/javascript", include_str!("../web/app.js")),
    ("/icon.svg", "image/svg+xml", ICON),
    ("/licenses.txt", "text/plain", include_str!("../web/licenses.txt")),
];
const ICON: &str = include_str!("../web/icon.svg");

/// 正开着的那一个，记在 `open.json` 里，再次打开时直接用它。
#[derive(Serialize, Deserialize)]
struct Running {
    port: u16,
    token: String,
    version: String,
    // 两个 Windows 预览阶段的包版本相同，旧服务还不认识补缺按钮。
    #[serde(default)]
    supplement: bool,
}

impl Running {
    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/#{}", self.port, self.token)
    }

    /// 那个端口上的真是它。端口谁都能占，直接把令牌发过去问，占着的别的账户就拿到了令牌，
    /// 还能把自己的页面摆到用户眼前。所以先出一道只有知道令牌才答得上来的题。
    fn ours(&self) -> bool {
        let Ok(quiz) = sys::random() else { return false };
        let answer = self.send(&format!("GET /proof/{quiz} HTTP/1.1\r\n\r\n"));
        answer.is_some_and(|answer| answer.ends_with(&proof(&self.token, &quiz)))
    }

    /// 叫它结束，听懂了返回真。
    fn quit(&self) -> bool {
        let token = &self.token;
        let ask = format!("POST /api/quit HTTP/1.1\r\nX-Token: {token}\r\nContent-Length: 2\r\n\r\n{{}}");
        self.send(&ask).is_some_and(|answer| answer.contains(" 200 "))
    }

    fn send(&self, request: &str) -> Option<String> {
        let near = SocketAddr::from(([127, 0, 0, 1], self.port));
        let mut stream = TcpStream::connect_timeout(&near, Duration::from_secs(1)).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
        stream.write_all(request.as_bytes()).ok()?;
        let mut answer = String::new();
        stream.take(4096).read_to_string(&mut answer).ok()?;
        Some(answer)
    }
}

/// 见 `Running::ours`。
fn proof(token: &str, quiz: &str) -> String {
    Sha256::digest(format!("codamend {token} {quiz}")).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn open(ctx: &mut Ctx, pin: bool, quiet: bool) -> Result<()> {
    ctx.refuse_sudo()?;
    if pin {
        return add_to_menu(ctx);
    }
    fs::create_dir_all(&ctx.layout.root).with_context(|| format!("无法创建 {}", ctx.layout.root.display()))?;
    // 串行化 open.json 探活、端口绑定与写入，防止两个进程同时启动出重复的孤儿后台服务。
    let open_guard = sys::lock(&ctx.layout.root.join("open.lock"))
        .with_context(|| format!("无法锁定 {}", ctx.layout.root.display()))?;
    let note = ctx.layout.open();
    let noted = |note: &Path| state::read_json::<Running>(note, "").ok().flatten();
    let mut patience = 0;
    if let Some(old) = noted(&note).filter(Running::ours) {
        if old.version == env!("CARGO_PKG_VERSION") && (cfg!(unix) || old.supplement) {
            present(&old, quiet);
            #[cfg(windows)]
            if !quiet && sys::is_double_clicked() {
                sys::hide_console_window();
            }
            return Ok(());
        }
        // 升级之后，旧版本的那个让位。等它把端口空出来：远程用的人转发的就是那个端口。
        if old.quit() {
            patience = 30;
        }
    }
    // 网页和给 AI 的清单里都写着怎么调用自己，下载来的文件却随时可能被移走。
    shim::install_self(ctx)?;
    let mut listener = TcpListener::bind(("127.0.0.1", PORT));
    while listener.is_err() && patience > 0 {
        patience -= 1;
        thread::sleep(Duration::from_millis(100));
        listener = TcpListener::bind(("127.0.0.1", PORT));
    }
    let listener = listener.or_else(|_| TcpListener::bind(("127.0.0.1", 0))).context("无法在本机打开网页服务")?;
    let port = listener.local_addr()?.port();
    let me =
        Running { port, token: sys::random()?, version: env!("CARGO_PKG_VERSION").into(), supplement: cfg!(windows) };
    // 按了 Ctrl-C 也要先把记着令牌的文件删掉，见下面的线程。
    let _hold = sys::hold();
    sys::write_private(&note, &serde_json::to_string(&me)?)?;

    let (asks, inbox) = channel();
    let hub = Arc::new(Hub { token: me.token.clone(), asks, state: Mutex::default(), bell: Condvar::new() });
    let last = Overview::cached(ctx);
    if !last.at.is_empty() {
        hub.publish(ctx, &last);
    }
    let stale = fs::metadata(ctx.layout.overview()).ok().and_then(|m| m.modified().ok()?.elapsed().ok());
    // Windows 的旧缓存可能还保存着第一步的手工删除提示，必须用本次核对结果替换。
    let weigh = cfg!(windows) || last.weighed.is_empty() || stale.is_none_or(|age| age.as_secs() > FRESH);
    let first = if weigh { Ask::all() } else { Ask { full: true, ..Ask::default() } };
    {
        let hub = hub.clone();
        thread::spawn(move || work(&hub, &inbox, first));
    }
    {
        let hub = hub.clone();
        thread::spawn(move || {
            // 连着两秒才算：刚做完的事，结果可能还没有送到网页。
            let mut idle = 0;
            while idle < 20 && !sys::stopped() {
                thread::sleep(Duration::from_millis(100));
                idle = if hub.abandoned() { idle + 1 } else { 0 };
            }
            // 已经有新的接手了，那里记的就是它，不能删。
            if noted(&note).is_some_and(|at| at.token == hub.token) {
                let _ = fs::remove_file(&note);
            }
            std::process::exit(if sys::stopped() { 130 } else { 0 });
        });
    }
    present(&me, quiet);
    println!("{}", ui::dim("网页关掉后会自己结束，也可以按 Ctrl-C。"));
    #[cfg(windows)]
    if !quiet && sys::is_double_clicked() {
        sys::hide_console_window();
    }
    drop(open_guard);
    serve(&hub, &listener);
    Ok(())
}

/// 告诉用户网址，能弹出浏览器就直接弹出来。
fn present(at: &Running, quiet: bool) {
    let url = at.url();
    if !quiet && sys::browse(&url) {
        println!("已在浏览器里打开。没有看到的话，手动打开这个网址：\n  {}", ui::cyan(&url));
        return;
    }
    println!("在浏览器里打开：\n  {}", ui::cyan(&url));
    if let Some(link) = sys::env("SSH_CONNECTION").filter(|_| !sys::has_desktop()) {
        let (link, port) = (link.to_string_lossy().into_owned(), at.port);
        let host = link.split(' ').nth(2).unwrap_or("这台机器");
        let user = sys::env("USER").map_or("用户".into(), |u| u.to_string_lossy().into_owned());
        println!("这台机器没有桌面。先在你自己的电脑上运行下面这行（地址换成你平时登录用的），再打开上面的网址：");
        println!("  {}", ui::cyan(&format!("ssh -N -L {port}:127.0.0.1:{port} {user}@{host}")));
    }
}

/// 放进应用菜单，以后点图标就能打开。
#[cfg(unix)]
fn add_to_menu(ctx: &mut Ctx) -> Result<()> {
    let _lock = ctx.begin()?;
    shim::install_self(ctx)?;
    let icon = ctx.layout.root.join("icon.svg");
    sys::write_file(&icon, ICON)?;
    let data = sys::env("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    let path = data.unwrap_or_else(|| ctx.home.join(".local/share")).join("applications/codamend.desktop");
    // `Exec` 有自己的一套转义，双引号里还要再转义一次反斜杠。
    let program = ctx.layout.program().display().to_string();
    let program: String = program
        .chars()
        .flat_map(|c| ["\\\\"].into_iter().filter(move |_| "\"`$\\".contains(c)).flat_map(str::chars).chain([c]))
        .collect();
    let after = format!(
        "[Desktop Entry]\nType=Application\nName=codamend\nComment=看清本机有什么、缺什么\nExec=\"{program}\" open\nIcon={}\nTerminal=false\nCategories=Development;\n",
        icon.display()
    );
    let before = fs::read_to_string(&path).ok();
    if before.as_ref() == Some(&after) {
        println!("应用菜单里已经有 codamend 了");
        return Ok(());
    }
    let step = Step::Write { path: path.clone(), before, after: Some(after), why: "放进应用菜单".into() };
    Journal::open(ctx.layout.journal()).apply("放进应用菜单", vec![step])?;
    println!("已放进应用菜单，以后在那里点 codamend 就能打开。撤销：codamend undo");
    Ok(())
}

/// 放进 Windows 开始菜单，点击图标零闪窗打开网页版。
#[cfg(windows)]
fn add_to_menu(ctx: &mut Ctx) -> Result<()> {
    let _lock = ctx.begin()?;
    shim::install_self(ctx)?;
    let path = win_lnk::start_menu_lnk_path(ctx);
    if !win_lnk::pin_to_path(ctx, &path)? {
        println!("开始菜单里已经有 codamend 了");
        return Ok(());
    }
    println!("已放进开始菜单，以后在那里点 codamend 就能打开。撤销：codamend undo");
    Ok(())
}

#[cfg(windows)]
mod win_lnk {
    use std::{
        ffi::{OsStr, OsString},
        fs,
        os::windows::ffi::{OsStrExt, OsStringExt},
        path::{Path, PathBuf},
        ptr::null_mut,
        sync::atomic::{AtomicU32, Ordering},
    };

    use anyhow::{Context, Result, anyhow, bail};

    use crate::{
        journal::{Journal, Step},
        state::Ctx,
        sys,
    };

    type Dword = u32;
    type Bool = i32;
    type Hresult = i32;

    const COINIT_APARTMENTTHREADED: Dword = 0x2;
    const CLSCTX_INPROC_SERVER: Dword = 0x1;
    const STGM_READ: Dword = 0x0;
    const SW_SHOWNORMAL: i32 = 1;
    const RPC_E_CHANGED_MODE: Hresult = -0x7FFE_FEF6; // 0x80010106
    const SHORTCUT_DESC: &str = "看清本机有什么、缺什么";
    const LNK_HEADER_MAGIC: [u8; 4] = [0x4C, 0x00, 0x00, 0x00];

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // CLSID_ShellLink {00021401-0000-0000-C000-000000000046}
    const CLSID_SHELL_LINK: Guid = Guid {
        data1: 0x0002_1401,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };

    // IID_IShellLinkW {000214F9-0000-0000-C000-000000000046}
    const IID_ISHELL_LINK_W: Guid = Guid {
        data1: 0x0002_14F9,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };

    // IID_IPersistFile {0000010b-0000-0000-C000-000000000046}
    const IID_IPERSIST_FILE: Guid = Guid {
        data1: 0x0000_010B,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };

    // FOLDERID_Programs {A77F5D77-2E2B-44C3-A6A2-ABA601054A51}
    const FOLDERID_PROGRAMS: Guid = Guid {
        data1: 0xA77F_5D77,
        data2: 0x2E2B,
        data3: 0x44C3,
        data4: [0xA6, 0xA2, 0xAB, 0xA6, 0x01, 0x05, 0x4A, 0x51],
    };

    #[repr(C)]
    struct IShellLinkWVtbl {
        query_interface:
            unsafe extern "system" fn(*mut IShellLinkW, *const Guid, *mut *mut core::ffi::c_void) -> Hresult,
        add_ref: unsafe extern "system" fn(*mut IShellLinkW) -> u32,
        release: unsafe extern "system" fn(*mut IShellLinkW) -> u32,
        get_path: unsafe extern "system" fn(*mut IShellLinkW, *mut u16, i32, *mut core::ffi::c_void, Dword) -> Hresult,
        get_id_list: usize,
        set_id_list: usize,
        get_description: unsafe extern "system" fn(*mut IShellLinkW, *mut u16, i32) -> Hresult,
        set_description: unsafe extern "system" fn(*mut IShellLinkW, *const u16) -> Hresult,
        get_working_directory: unsafe extern "system" fn(*mut IShellLinkW, *mut u16, i32) -> Hresult,
        set_working_directory: unsafe extern "system" fn(*mut IShellLinkW, *const u16) -> Hresult,
        get_arguments: unsafe extern "system" fn(*mut IShellLinkW, *mut u16, i32) -> Hresult,
        set_arguments: unsafe extern "system" fn(*mut IShellLinkW, *const u16) -> Hresult,
        get_hotkey: usize,
        set_hotkey: usize,
        get_show_cmd: usize,
        set_show_cmd: unsafe extern "system" fn(*mut IShellLinkW, i32) -> Hresult,
        get_icon_location: unsafe extern "system" fn(*mut IShellLinkW, *mut u16, i32, *mut i32) -> Hresult,
        set_icon_location: unsafe extern "system" fn(*mut IShellLinkW, *const u16, i32) -> Hresult,
        set_relative_path: usize,
        resolve: usize,
        set_path: unsafe extern "system" fn(*mut IShellLinkW, *const u16) -> Hresult,
    }

    #[repr(C)]
    struct IShellLinkW {
        vtbl: *const IShellLinkWVtbl,
    }

    #[repr(C)]
    struct IPersistFileVtbl {
        query_interface: usize,
        add_ref: usize,
        release: unsafe extern "system" fn(*mut IPersistFile) -> u32,
        get_class_id: usize,
        is_dirty: usize,
        load: unsafe extern "system" fn(*mut IPersistFile, *const u16, Dword) -> Hresult,
        save: unsafe extern "system" fn(*mut IPersistFile, *const u16, Bool) -> Hresult,
        save_completed: usize,
        get_cur_file: usize,
    }

    #[repr(C)]
    struct IPersistFile {
        vtbl: *const IPersistFileVtbl,
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(pv_reserved: *mut core::ffi::c_void, dw_co_init: Dword) -> Hresult;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const Guid,
            p_unk_outer: *mut core::ffi::c_void,
            dw_cls_context: Dword,
            riid: *const Guid,
            ppv: *mut *mut core::ffi::c_void,
        ) -> Hresult;
        fn CoTaskMemFree(pv: *mut core::ffi::c_void);
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            dw_flags: Dword,
            h_token: *mut core::ffi::c_void,
            ppsz_path: *mut *mut u16,
        ) -> Hresult;
    }

    struct ComInitGuard {
        uninit: bool,
    }

    impl ComInitGuard {
        fn init() -> Result<Self> {
            crate::sys::warm_winsock_before_shell();
            let hr = unsafe { CoInitializeEx(null_mut(), COINIT_APARTMENTTHREADED) };
            if hr >= 0 {
                Ok(Self { uninit: true })
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self { uninit: false })
            } else {
                bail!("初始化 COM 失败：0x{:08X}", hr as u32)
            }
        }
    }

    impl Drop for ComInitGuard {
        fn drop(&mut self) {
            if self.uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct ShellLinkGuard(*mut IShellLinkW);

    impl Drop for ShellLinkGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { ((*(*self.0).vtbl).release)(self.0) };
            }
        }
    }

    struct PersistFileGuard(*mut IPersistFile);

    impl Drop for PersistFileGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { ((*(*self.0).vtbl).release)(self.0) };
            }
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(super) struct LinkSpec {
        pub target: PathBuf,
        pub arguments: String,
        pub working_dir: PathBuf,
        pub icon_path: PathBuf,
        pub icon_index: i32,
        pub description: String,
    }

    fn to_wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn from_wide_buf(buf: &[u16]) -> OsString {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        OsString::from_wide(&buf[..len])
    }

    fn check_hr(hr: Hresult, what: &str) -> Result<()> {
        if hr >= 0 { Ok(()) } else { Err(anyhow!("{what}失败：0x{:08X}", hr as u32)) }
    }

    pub(super) fn conhost_path() -> PathBuf {
        let sys_root = sys::env("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        sys_root.join(r"System32\conhost.exe")
    }

    pub(super) fn desired_spec(ctx: &Ctx) -> LinkSpec {
        let program = ctx.layout.program();
        LinkSpec {
            target: conhost_path(),
            arguments: format!("--headless \"{}\" open", program.display()),
            working_dir: ctx.home.clone(),
            icon_path: program,
            icon_index: 0,
            description: SHORTCUT_DESC.to_owned(),
        }
    }

    /// 解析当前用户的开始菜单程序目录（`%APPDATA%\Microsoft\Windows\Start Menu\Programs\codamend.lnk`）。
    pub(super) fn start_menu_lnk_path(ctx: &Ctx) -> PathBuf {
        let folder = if sys::is_real_profile_home(&ctx.home) {
            crate::sys::warm_winsock_before_shell();
            let mut raw: *mut u16 = null_mut();
            unsafe {
                let hr = SHGetKnownFolderPath(&FOLDERID_PROGRAMS, 0, null_mut(), &mut raw);
                let out = if hr >= 0 && !raw.is_null() {
                    let mut len = 0usize;
                    while *raw.add(len) != 0 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(raw, len);
                    Some(PathBuf::from(OsString::from_wide(slice)))
                } else {
                    None
                };
                if !raw.is_null() {
                    CoTaskMemFree(raw.cast());
                }
                out
            }
        } else {
            None
        };
        let programs = folder.unwrap_or_else(|| {
            let appdata = if sys::is_real_profile_home(&ctx.home) {
                sys::env("APPDATA").map(PathBuf::from).unwrap_or_else(|| ctx.home.join(r"AppData\Roaming"))
            } else {
                ctx.home.join(r"AppData\Roaming")
            };
            appdata.join(r"Microsoft\Windows\Start Menu\Programs")
        });
        programs.join("codamend.lnk")
    }

    /// 通过 COM `IShellLinkW` + `IPersistFile::Save` 生成真实 `.lnk` 文件。
    pub(super) fn write_shell_link(lnk_path: &Path, spec: &LinkSpec) -> Result<()> {
        if let Some(parent) = lnk_path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("无法创建目录 {}", parent.display()))?;
        }
        let _com = ComInitGuard::init()?;
        let mut sl_raw: *mut core::ffi::c_void = null_mut();
        let hr = unsafe {
            CoCreateInstance(&CLSID_SHELL_LINK, null_mut(), CLSCTX_INPROC_SERVER, &IID_ISHELL_LINK_W, &mut sl_raw)
        };
        check_hr(hr, "创建 IShellLinkW ")?;
        let sl = ShellLinkGuard(sl_raw.cast());
        let sv = unsafe { &*(*sl.0).vtbl };
        unsafe {
            check_hr((sv.set_path)(sl.0, to_wide(spec.target.as_os_str()).as_ptr()), "设置快捷方式目标")?;
            check_hr((sv.set_arguments)(sl.0, to_wide(OsStr::new(&spec.arguments)).as_ptr()), "设置快捷方式参数")?;
            check_hr(
                (sv.set_working_directory)(sl.0, to_wide(spec.working_dir.as_os_str()).as_ptr()),
                "设置快捷方式工作目录",
            )?;
            check_hr(
                (sv.set_icon_location)(sl.0, to_wide(spec.icon_path.as_os_str()).as_ptr(), spec.icon_index),
                "设置快捷方式图标",
            )?;
            check_hr((sv.set_description)(sl.0, to_wide(OsStr::new(&spec.description)).as_ptr()), "设置快捷方式描述")?;
            check_hr((sv.set_show_cmd)(sl.0, SW_SHOWNORMAL), "设置快捷方式窗口模式")?;
        }

        let mut pf_raw: *mut core::ffi::c_void = null_mut();
        let hr_qi = unsafe { (sv.query_interface)(sl.0, &IID_IPERSIST_FILE, &mut pf_raw) };
        check_hr(hr_qi, "获取 IPersistFile ")?;
        let pf = PersistFileGuard(pf_raw.cast());
        let pv = unsafe { &*(*pf.0).vtbl };
        let hr_save = unsafe { (pv.save)(pf.0, to_wide(lnk_path.as_os_str()).as_ptr(), 1) };
        check_hr(hr_save, "保存 .lnk 快捷方式")?;

        let bytes = fs::read(lnk_path).with_context(|| format!("无法校验生成的快捷方式 {}", lnk_path.display()))?;
        if bytes.get(..4) != Some(&LNK_HEADER_MAGIC) {
            bail!("生成的快捷方式文件头异常：{}", lnk_path.display());
        }
        Ok(())
    }

    /// 读取已有 `.lnk` 快捷方式的核心字段，用于幂等判定与单元测试校验。
    pub(super) fn read_shell_link(lnk_path: &Path) -> Result<LinkSpec> {
        let _com = ComInitGuard::init()?;
        let mut sl_raw: *mut core::ffi::c_void = null_mut();
        let hr = unsafe {
            CoCreateInstance(&CLSID_SHELL_LINK, null_mut(), CLSCTX_INPROC_SERVER, &IID_ISHELL_LINK_W, &mut sl_raw)
        };
        check_hr(hr, "创建 IShellLinkW ")?;
        let sl = ShellLinkGuard(sl_raw.cast());
        let sv = unsafe { &*(*sl.0).vtbl };

        let mut pf_raw: *mut core::ffi::c_void = null_mut();
        let hr_qi = unsafe { (sv.query_interface)(sl.0, &IID_IPERSIST_FILE, &mut pf_raw) };
        check_hr(hr_qi, "获取 IPersistFile ")?;
        let pf = PersistFileGuard(pf_raw.cast());
        let pv = unsafe { &*(*pf.0).vtbl };
        let hr_load = unsafe { (pv.load)(pf.0, to_wide(lnk_path.as_os_str()).as_ptr(), STGM_READ) };
        check_hr(hr_load, "读取 .lnk 快捷方式")?;

        let mut buf = vec![0u16; 4096];
        let cap = buf.len() as i32;
        unsafe { check_hr((sv.get_path)(sl.0, buf.as_mut_ptr(), cap, null_mut(), 0), "读取快捷方式目标")? };
        let target = PathBuf::from(from_wide_buf(&buf));

        buf.fill(0);
        unsafe { check_hr((sv.get_arguments)(sl.0, buf.as_mut_ptr(), cap), "读取快捷方式参数")? };
        let arguments = from_wide_buf(&buf).to_string_lossy().into_owned();

        buf.fill(0);
        unsafe { check_hr((sv.get_working_directory)(sl.0, buf.as_mut_ptr(), cap), "读取快捷方式工作目录")? };
        let working_dir = PathBuf::from(from_wide_buf(&buf));

        buf.fill(0);
        let mut icon_index = 0i32;
        unsafe {
            check_hr((sv.get_icon_location)(sl.0, buf.as_mut_ptr(), cap, &mut icon_index), "读取快捷方式图标")?;
        }
        let icon_path = PathBuf::from(from_wide_buf(&buf));

        buf.fill(0);
        unsafe { check_hr((sv.get_description)(sl.0, buf.as_mut_ptr(), cap), "读取快捷方式描述")? };
        let description = from_wide_buf(&buf).to_string_lossy().into_owned();

        Ok(LinkSpec { target, arguments, working_dir, icon_path, icon_index, description })
    }

    fn same_win_path(a: &Path, b: &Path) -> bool {
        let norm = |p: &Path| p.display().to_string().replace('/', r"\").trim_end_matches('\\').to_ascii_lowercase();
        norm(a) == norm(b)
    }

    fn matches_spec(existing: &LinkSpec, want: &LinkSpec) -> bool {
        same_win_path(&existing.target, &want.target)
            && existing.arguments == want.arguments
            && same_win_path(&existing.working_dir, &want.working_dir)
            && same_win_path(&existing.icon_path, &want.icon_path)
            && existing.icon_index == want.icon_index
    }

    pub(super) fn build_pin_step(ctx: &Ctx, staged: PathBuf, lnk_path: &Path) -> Step {
        Step::Move {
            from: staged, to: lnk_path.to_path_buf(), why: format!("放进开始菜单（{}）", ctx.show(lnk_path))
        }
    }

    /// 生成 `.lnk` 并通过 `Journal` `Step::Move` 记账落位，使 `codamend undo` 能干净撤回删除快捷方式。
    pub(super) fn pin_to_path(ctx: &Ctx, lnk_path: &Path) -> Result<bool> {
        let want = desired_spec(ctx);
        if lnk_path.exists() {
            if read_shell_link(lnk_path).is_ok_and(|now| matches_spec(&now, &want)) {
                return Ok(false);
            }
            bail!("{} 已存在且指向别处，未覆盖", ctx.show(lnk_path));
        }
        if let Some(parent) = lnk_path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("无法创建目录 {}", parent.display()))?;
        }
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let staged =
            ctx.layout.root.join("menu").join(format!("codamend-{}-{}-{seq}.lnk", sys::now(), std::process::id()));
        write_shell_link(&staged, &want)?;
        let step = build_pin_step(ctx, staged.clone(), lnk_path);
        if let Err(e) = Journal::open(ctx.layout.journal()).apply("放进开始菜单", vec![step]) {
            let _ = fs::remove_file(&staged);
            return Err(e);
        }
        Ok(true)
    }
}

/// 要后台做的事。
#[derive(Default)]
struct Ask {
    /// 全盘扫描，否则只核对已知的位置。
    full: bool,
    /// 重新量哪几类的大小。
    weigh: BTreeSet<Part>,
}

impl Ask {
    fn all() -> Self {
        Self { full: true, weigh: Part::ALL.into() }
    }

    fn and(mut self, other: Self) -> Self {
        self.full |= other.full;
        self.weigh.extend(other.weigh);
        self
    }
}

/// 网页和后台之间共用的一切。
struct Hub {
    token: String,
    asks: Sender<Ask>,
    state: Mutex<State>,
    bell: Condvar,
}

#[derive(Default)]
struct State {
    /// 每变一次加一，网页靠它知道有没有新消息。
    rev: u64,
    /// 正在做什么；空的就是都做完了。
    stage: String,
    scanning: bool,
    trouble: String,
    data: Arc<Vec<u8>>,
    data_rev: u64,
    overview: Arc<Overview>,
    /// 用户终端里的环境变量，清缓存的命令要靠它找到程序。
    env: Vars,
    job: Option<Job>,
    jobs: u64,
    /// 还有几件事在排队，见 `work`。
    waiting: usize,
    polls: usize,
    seen: Option<Instant>,
    bye: Option<Instant>,
    quit: bool,
}

/// 正在进行、或刚做完的一件事。
struct Job {
    id: u64,
    act: String,
    title: String,
    lines: Vec<String>,
    /// 做完了没有，成没成。
    done: Option<bool>,
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set(&self, change: impl FnOnce(&mut State)) {
        let mut state = self.lock();
        change(&mut state);
        state.rev += 1;
        self.bell.notify_all();
    }

    fn ask(&self, ask: Ask) {
        self.lock().waiting += 1;
        let _ = self.asks.send(ask);
    }

    fn stage(&self, text: &str, scanning: bool) {
        self.set(|s| (s.stage, s.scanning) = (text.to_owned(), scanning));
    }

    fn publish(&self, ctx: &Ctx, o: &Overview) {
        let data = Arc::new(view(ctx, o).to_string().into_bytes());
        let o = Arc::new(o.clone());
        self.set(|s| (s.data, s.data_rev, s.overview) = (data, s.data_rev + 1, o));
    }

    /// 网页都关了，或者很久没有来过，或者有人叫它结束。手上的事总要先做完。
    fn abandoned(&self) -> bool {
        let s = self.lock();
        let busy = s.job.as_ref().is_some_and(|j| j.done.is_none());
        let quiet = s.seen.is_none_or(|at| at.elapsed() > IDLE);
        let started = s.seen.is_some() || overview::uptime() > IDLE;
        let left = s.polls == 0 && (s.bye.is_some_and(|at| at.elapsed() > GRACE) || quiet && started);
        !busy && (s.quit || left)
    }
}

/// 后台：扫描、诊断、量大小。同一时间只做一件。
fn work(hub: &Hub, inbox: &Receiver<Ask>, mut ask: Ask) {
    loop {
        let mut rest = BTreeSet::new();
        let done = look(hub, ask, &mut rest);
        hub.set(|s| {
            s.stage.clear();
            s.scanning = false;
            s.trouble = done.err().map(|e| format!("{e:#}")).unwrap_or_default();
        });
        let Ok(next) = inbox.recv() else { return };
        // 攒在一起的，做一遍就够。
        let all: Vec<Ask> = [next].into_iter().chain(inbox.try_iter()).collect();
        hub.lock().waiting -= all.len();
        ask = all.into_iter().fold(Ask { full: false, weigh: rest }, Ask::and);
    }
}

/// 盘点一遍，边做边让网页看到。量大小时有了别的事就停下，没量完的留在 `rest` 里。
fn look(hub: &Hub, ask: Ask, rest: &mut BTreeSet<Part>) -> Result<()> {
    let mut ctx = Ctx::load()?;
    hub.stage(if ask.full { "正在扫描磁盘" } else { "正在核对" }, ask.full);
    let (facts, mut o) = overview::gather(&ctx, ask.full);
    ctx.sync()?;
    let env = facts.main().env.clone();
    hub.set(|s| s.env = env);
    hub.publish(&ctx, &o);
    hub.stage("正在诊断环境", false);
    o.findings = doctor::diagnose(&ctx, &facts);
    // 结果只是缓存，写不进去也不影响这一次。
    let _ = o.save(&ctx);
    agents::refresh(&ctx, &o);
    hub.publish(&ctx, &o);
    #[cfg(unix)]
    if ask.weigh.is_empty() {
        return Ok(());
    }
    let used = Used::gather(&ctx, &facts);
    #[cfg(windows)]
    {
        o.orphans = crate::win::orphans::candidates(&ctx, &facts, &used);
        hub.publish(&ctx, &o);
    }
    *rest = ask.weigh;
    while let Some(part) = rest.first().copied() {
        let tell = |what: &str| {
            let free = hub.lock().waiting == 0;
            if free {
                hub.stage(&format!("正在量大小：{what}"), false);
            }
            free
        };
        if !o.weigh(&ctx, &facts, &used, part, &tell) {
            break;
        }
        rest.pop_first();
        let _ = o.save(&ctx);
        hub.publish(&ctx, &o);
    }
    Ok(())
}

fn serve(hub: &Arc<Hub>, listener: &TcpListener) {
    static OPEN: AtomicUsize = AtomicUsize::new(0);
    for stream in listener.incoming().flatten() {
        // 正常的网页同时只会有几个请求。
        if OPEN.fetch_add(1, Ordering::Relaxed) >= 64 {
            OPEN.fetch_sub(1, Ordering::Relaxed);
            continue;
        }
        let hub = hub.clone();
        let handle = move || {
            // 对方中途断开是常事，不用理会。
            let _ = answer(&hub, stream);
            OPEN.fetch_sub(1, Ordering::Relaxed);
        };
        if thread::Builder::new().spawn(handle).is_err() {
            OPEN.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

struct Request {
    method: String,
    path: String,
    token: String,
    gzip: bool,
    body: Vec<u8>,
}

/// 读一个请求。太长的、说不清长度的都不理。
fn receive(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream.take(64 << 10));
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next()?.to_owned(), parts.next()?.to_owned());
    let mut out = Request { method, path, token: String::new(), gzip: false, body: Vec::new() };
    let mut length = 0;
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let Some((name, value)) = line.trim_end().split_once(':') else { break };
        match name.to_ascii_lowercase().as_str() {
            "x-token" => out.token = value.trim().to_owned(),
            "accept-encoding" => out.gzip = value.contains("gzip"),
            "content-length" => length = value.trim().parse().ok()?,
            _ => {}
        }
    }
    out.body.resize(Some(length).filter(|n| *n <= 32 << 10)?, 0);
    reader.read_exact(&mut out.body).ok()?;
    Some(out)
}

/// 判断连接对端的用户标识是否属于本机其他账户。
///
/// Windows 上 `OpenProcess` 遇到其他账户返回 `ERROR_ACCESS_DENIED (5)` 时，`sys::peer_uid`
/// 返回 `Some(u32::MAX)`（Fail-Closed），此处识别为非 `0` 且非当前用户并立即拒绝连接。
fn peer_is_foreign(peer: Option<u32>, self_uid: u32) -> bool {
    peer.is_some_and(|uid| uid != 0 && uid != self_uid)
}

fn is_foreign_peer(local: SocketAddr, peer: SocketAddr) -> bool {
    peer_is_foreign(sys::peer_uid(local, peer), sys::euid())
}

fn answer(hub: &Arc<Hub>, stream: TcpStream) -> std::io::Result<()> {
    let foreign = is_foreign_peer(stream.local_addr()?, stream.peer_addr()?);
    answer_with_peer(hub, stream, foreign)
}

fn answer_with_peer(hub: &Arc<Hub>, stream: TcpStream, foreign_peer: bool) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    // 令牌万一被同一台机器上的别人看到，也连不进来。root / SYSTEM 本来就什么都能看，端口转发也可能用它的身份。
    if foreign_peer {
        return Ok(());
    }
    let Some(request) = receive(&stream) else { return Ok(()) };
    let send = |code: &str, kind: &str, body: &[u8]| reply(&stream, code, kind, body, request.gzip);
    if request.method == "GET" {
        if let Some(quiz) = request.path.strip_prefix("/proof/").filter(|quiz| quiz.len() == 32) {
            return send("200 OK", "text/plain", proof(&hub.token, quiz).as_bytes());
        }
        return match PAGE.iter().find(|(path, ..)| *path == request.path) {
            Some((_, kind, text)) => send("200 OK", kind, text.as_bytes()),
            None => send("404 Not Found", "text/plain", "没有这个页面".as_bytes()),
        };
    }
    let same = request.token.len() == hub.token.len()
        && request.token.bytes().zip(hub.token.bytes()).fold(0, |diff, (a, b)| diff | (a ^ b)) == 0;
    let json = "application/json";
    if !same {
        return send("403 Forbidden", json, json!({ "error": "令牌不对" }).to_string().as_bytes());
    }
    let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    let what = request.path.strip_prefix("/api/").filter(|_| request.method == "POST").unwrap_or_default();
    if what == "overview" {
        let data = hub.lock().data.clone();
        return send("200 OK", json, &data);
    }
    let result = match what {
        "state" => Ok(poll(hub, &body)),
        "have" => have(hub, &body),
        "do" => act(hub, &body).map(|job| json!({ "job": job })),
        "scan" => {
            hub.ask(Ask::all());
            hub.stage("正在扫描磁盘", true);
            Ok(json!({}))
        }
        "bye" => {
            hub.lock().bye = Some(Instant::now());
            Ok(json!({}))
        }
        "quit" => {
            hub.lock().quit = true;
            Ok(json!({}))
        }
        _ => Err(anyhow::anyhow!("不认识的请求")),
    };
    match result {
        Ok(value) => send("200 OK", json, value.to_string().as_bytes()),
        Err(e) => send("400 Bad Request", json, json!({ "error": format!("{e:#}") }).to_string().as_bytes()),
    }
}

fn reply(mut stream: &TcpStream, code: &str, kind: &str, body: &[u8], gzip: bool) -> std::io::Result<()> {
    let packed = (gzip && body.len() > 4096).then(|| {
        let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        out.write_all(body).and_then(|()| out.finish())
    });
    let packed = packed.transpose()?;
    let encoding = if packed.is_some() { "Content-Encoding: gzip\r\n" } else { "" };
    let body = packed.as_deref().unwrap_or(body);
    // 页面只用自己带的脚本和样式，不联网，也不执行写在页面里的代码；别的网站不能把它嵌进去骗人点按钮。
    let policy = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; \
                  base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
    let head = format!(
        "HTTP/1.1 {code}\r\nContent-Type: {kind}; charset=utf-8\r\nContent-Length: {}\r\n{encoding}\
         Content-Security-Policy: {policy}\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)
}

/// 有新消息就马上回答，没有就等一会儿。
fn poll(hub: &Hub, body: &Value) -> Value {
    let known = body["rev"].as_u64().unwrap_or(0);
    let start = Instant::now();
    let dirs = body["dirs"].as_u64().unwrap_or(0);
    let mut s = hub.lock();
    (s.polls, s.bye) = (s.polls + 1, None);
    while s.rev == known && !(s.scanning && overview::progress() != dirs && start.elapsed().as_millis() > 200) {
        let Some(left) = WAIT.checked_sub(start.elapsed()) else { break };
        let pause = if s.scanning { left.min(Duration::from_millis(100)) } else { left };
        s = hub.bell.wait_timeout(s, pause).unwrap_or_else(|e| e.into_inner()).0;
    }
    (s.polls, s.seen) = (s.polls.saturating_sub(1), Some(Instant::now()));
    let job = s.job.as_ref().map(|job| {
        let seen = if body["job"].as_u64() == Some(job.id) { body["line"].as_u64().unwrap_or(0) } else { 0 };
        let lines = job.lines.get(seen as usize..).unwrap_or_default();
        json!({ "id": job.id, "act": job.act, "title": job.title, "from": seen, "lines": lines, "done": job.done })
    });
    let dirs = s.scanning.then(overview::progress);
    json!({ "rev": s.rev, "stage": s.stage, "dirs": dirs, "trouble": s.trouble, "data": s.data_rev, "job": job })
}

fn have(hub: &Hub, body: &Value) -> Result<Value> {
    let name = body["name"].as_str().unwrap_or_default().trim();
    let env = hub.lock().env.clone();
    let env = if env.is_empty() { overview::vars() } else { env };
    let ctx = Ctx::load()?;
    let me = me(&ctx, hub.lock().overview.attached);
    let mut places = overview::find(&ctx, name, &env);
    places.iter_mut().flat_map(|p| [&mut p.how, &mut p.copy]).for_each(|text| *text = cli::spell(text, &me));
    Ok(json!({ "name": name, "places": places }))
}

/// 没有接入时，`codamend` 还不在 PATH 里，照抄的命令要写全（PowerShell 命令位带空格时自动前置 `& `）。
fn me(ctx: &Ctx, attached: bool) -> String {
    if attached {
        "codamend".to_owned()
    } else {
        ui::CommandDialect::host().call_program(&ctx.layout.program(), &ctx.home)
    }
}

fn adoption_path(i: &Install) -> &Path {
    if cfg!(windows) { &i.exe } else { &i.root }
}

// 同一项目可能同时缺 Node 和 Python，按钮不能只用目录来区分。
fn install_target(g: &Gap) -> String {
    if cfg!(windows) { format!("{}|{}", g.dir.display(), g.what) } else { g.dir.display().to_string() }
}

fn supported_action(action: &str) -> bool {
    cfg!(unix) || !matches!(action, "plan" | "rescue" | "merge" | "purge")
}

/// 网页上的按钮能做的事，只有这些。参数必须是盘点结果里已有的，不接受别的。
fn act(hub: &Arc<Hub>, body: &Value) -> Result<u64> {
    let ctx = Ctx::load()?;
    ctx.refuse_sudo()?;
    let (act, arg) = (body["act"].as_str().unwrap_or_default(), body["arg"].as_str().unwrap_or_default());
    if !supported_action(act) {
        bail!("Windows 暂不开放自动修复和重复运行时合并，清空隔离区请用命令行确认");
    }
    let (o, env) = {
        let s = hub.lock();
        (s.overview.clone(), s.env.clone())
    };
    #[cfg(windows)]
    if env.is_empty() && matches!(act, "install" | "fresh" | "adopt" | "cache" | "tool") {
        bail!("正在核对本机环境，请稍后再试");
    }
    let place = Path::new(arg);
    let own = |args: &[&str]| {
        let mut cmd = Command::new(ctx.layout.program());
        cmd.args(args).env("NO_COLOR", "1").env("CODAMEND_HOME", &ctx.layout.root);
        cmd
    };
    // 别的工具自己的命令，在用户终端的环境里运行。有的工具发现没人在看，就会等着确认。
    #[cfg(unix)]
    let shell = |text: &str| {
        let mut cmd = sys::tool("sh");
        cmd.args(["-c", text]);
        cmd.env_clear().envs(&env).env("NO_COLOR", "1").env("CI", "1");
        // 有的命令要看在哪里运行，不能是启动网页时碰巧所在的那个项目。
        cmd.current_dir(&ctx.home);
        cmd
    };
    let mut again = Ask::default();
    let (title, mut cmd) = match act {
        "plan" => ("查看修复方案".to_owned(), own(&["rescue", "--json"])),
        "rescue" => ("修复环境".to_owned(), own(&["rescue", "--apply"])),
        // `fresh` 是本机有一份没有运行过的，用户不想用它。
        "install" | "fresh" => {
            let (title, mut cmd) = match Runtime::ALL.into_iter().find(|rt| rt.id() == arg) {
                Some(rt) => (format!("安装 {}", rt.label()), own(&["install", rt.id()])),
                None => {
                    let wanted = |g: &&Gap| g.kind == Miss::Runtime && install_target(g) == arg;
                    let gap = o.projects.iter().flat_map(|p| &p.gaps).find(wanted).context("没有这个项目")?;
                    let mut cmd = own(&["install"]);
                    #[cfg(windows)]
                    {
                        let rt = Runtime::ALL
                            .into_iter()
                            .find(|rt| gap.what.split_whitespace().next() == Some(rt.label()))
                            .context("没有这个运行时")?;
                        cmd.args(["--only", rt.id()]);
                    }
                    cmd.current_dir(&gap.dir);
                    (format!("安装 {}", gap.what), cmd)
                }
            };
            cmd.args((act == "fresh").then_some("--fresh"));
            (title, cmd)
        }
        "adopt" => {
            let i = o.installs.iter().find(|i| adoption_path(i) == place && needs::idle(i)).context("没有这份安装")?;
            let mut cmd = own(&["adopt", "--"]);
            #[cfg(windows)]
            anyhow::ensure!(
                scan::adopt_target(&ctx, &i.exe)? == i.exe && i.fresh(),
                "这份程序有变化，请重新扫描并确认"
            );
            cmd.arg(adoption_path(i));
            (format!("登记 {} {}", i.runtime.label(), i.version), cmd)
        }
        "undo" => {
            let list = Journal::open(ctx.layout.journal()).list()?;
            let record =
                list.into_iter().find(|r| r.id == arg && r.status != Status::Undone).context("没有这条记录")?;
            if record.steps.iter().any(|s| matches!(s, Step::Move { .. })) {
                again.weigh.insert(Part::Runtimes);
            }
            (format!("撤销“{}”", record.title), own(&["undo", &record.id]))
        }
        "merge" => {
            let spare = o.spares.iter().find(|s| s.merge && s.root == place).context("没有这份副本")?;
            again.weigh.insert(Part::Runtimes);
            let mut cmd = own(&["clean", "--"]);
            cmd.arg(&spare.root);
            (format!("合并 {}", spare.spec), cmd)
        }
        "purge" => {
            again.weigh.insert(Part::Runtimes);
            ("清空隔离区".to_owned(), own(&["clean", "--purge", "--yes"]))
        }
        #[cfg(windows)]
        "orphan" => {
            let (root, _) = o.orphans.iter().find(|(dir, _)| dir == place).context("没有这个可隔离的环境")?;
            let mut cmd = own(&["clean", "--orphan"]);
            cmd.arg(root);
            again = Ask::all();
            ("隔离虚拟环境".to_owned(), cmd)
        }
        "cache" => {
            let cache = o.caches.iter().find(|c| c.dir == place).context("没有这块缓存")?;
            anyhow::ensure!(cache.safe, "这块缓存不能一键清理");
            // 永远不执行缓存文件里写着的文本。Windows 命令行会全盘复查并重新判断占用。
            #[cfg(windows)]
            let cmd = {
                let mut cmd = own(&["clean", "--cache"]);
                cmd.arg(&cache.dir);
                cmd
            };
            #[cfg(unix)]
            let cmd = {
                let fix = crate::clean::command(&ctx, &cache.dir, &env, &|cmd| o.call(&ctx, &env, cmd));
                shell(&fix.context("这块缓存不能一键清理")?)
            };
            again.weigh.insert(Part::Caches);
            (format!("清理 {}", cache.name), cmd)
        }
        "tool" => {
            let wanted = |g: &&Gap| g.kind == Miss::Tool && g.what == arg;
            let gap = o.projects.iter().flat_map(|p| &p.gaps).find(wanted).context("没有项目要用它")?;
            if !needs::simple(&gap.fix) {
                bail!("它要你自己来装");
            }
            #[cfg(windows)]
            let cmd = {
                let name = needs::simple_tool(&gap.fix).context("不支持一键安装这个工具")?;
                anyhow::ensure!(gap.what.eq_ignore_ascii_case(name), "工具名称不一致，请重新扫描");
                own(&["install", "--tool", name])
            };
            #[cfg(unix)]
            let cmd = shell(&gap.fix);
            (format!("安装 {}", gap.what), cmd)
        }
        "tell" | "untell" => {
            let flag = if act == "tell" { "--write" } else { "--remove" };
            let mut cmd = own(&["agents", flag]);
            if !arg.is_empty() {
                let known = o.tools.iter().any(|t| t.file == place) || ctx.state.told.contains(place);
                cmd.arg(known.then_some(place).context("没有这个文件")?);
            }
            (if act == "tell" { "把清单写给 AI" } else { "拿掉给 AI 的清单" }.to_owned(), cmd)
        }
        _ => bail!("不认识的操作"),
    };
    let id = {
        let mut s = hub.lock();
        if s.job.as_ref().is_some_and(|j| j.done.is_none()) {
            bail!("上一件事还没有做完");
        }
        s.jobs += 1;
        s.rev += 1;
        s.job = Some(Job { id: s.jobs, act: act.to_owned(), title, lines: Vec::new(), done: None });
        hub.bell.notify_all();
        s.jobs
    };
    let hub = hub.clone();
    let look_again = act != "plan";
    thread::spawn(move || {
        let ok = run(&hub, &mut cmd);
        if look_again {
            // 清单写没写进去、多了哪条改动记录，不用重新盘点就知道。
            if let Ok(ctx) = Ctx::load() {
                let o = hub.lock().overview.clone();
                hub.publish(&ctx, &o);
            }
            hub.ask(again);
        }
        hub.set(|s| s.job.iter_mut().for_each(|j| j.done = Some(ok)));
    });
    Ok(id)
}

/// 运行一条命令，把它说的话一行行转给网页。
fn run(hub: &Arc<Hub>, cmd: &mut Command) -> bool {
    let say = |line: String| hub.set(|s| s.job.iter_mut().for_each(|j| j.lines.push(line.clone())));
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) => {
            say(format!("无法运行：{e}"));
            return false;
        }
    };
    let errors = child.stderr.take().map(|err| {
        let hub = hub.clone();
        thread::spawn(move || relay(&hub, err))
    });
    if let Some(out) = child.stdout.take() {
        relay(hub, out);
    }
    errors.into_iter().for_each(|t| _ = t.join());
    child.wait().is_ok_and(|status| status.success())
}

/// 下载进度用回车覆盖同一行，网页上也一样，只留最后一次。
fn relay(hub: &Hub, from: impl Read) {
    let mut from = BufReader::new(from);
    let mut line = Vec::new();
    while from.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        let text = String::from_utf8_lossy(&line);
        let last = text.trim_end().rsplit('\r').next().unwrap_or_default().to_owned();
        hub.set(|s| s.job.iter_mut().filter(|j| j.lines.len() < 5000).for_each(|j| j.lines.push(last.clone())));
        line.clear();
    }
}

/// 将运行时的安装来源格式化为简短直观的中文标签。Linux 上和命令行 `ls` 说的一字不差。
fn owner_label(owner: &Owner) -> String {
    let raw = owner.name.trim();
    if cfg!(unix) {
        return raw.to_owned();
    }
    match (owner.kind, raw) {
        (OwnerKind::Standalone, "" | "独立安装" | "独立目录") => "独立目录".to_owned(),
        (OwnerKind::Managed, "" | "codamend") => "codamend".to_owned(),
        (OwnerKind::Stub, _) => "应用商店占位程序".to_owned(),
        (OwnerKind::Bundled, "") => "应用自带".to_owned(),
        (OwnerKind::Temp, "") => "临时目录".to_owned(),
        (OwnerKind::System, "" | "系统") => "系统安装".to_owned(),
        (_, name) => match name.to_ascii_lowercase().as_str() {
            "volta" => "Volta".to_owned(),
            "scoop" => "Scoop".to_owned(),
            "choco" | "chocolatey" => "Chocolatey".to_owned(),
            "winget" => "winget".to_owned(),
            "pymanager" => "Python 安装管理器".to_owned(),
            "nvm-windows" => "nvm-windows".to_owned(),
            "pyenv-win" => "pyenv-win".to_owned(),
            "fnm" => "fnm".to_owned(),
            "uv" => "uv".to_owned(),
            "conda" => "conda".to_owned(),
            "mise" => "mise".to_owned(),
            "jabba" => "jabba".to_owned(),
            _ if name.is_empty() => "独立目录".to_owned(),
            _ => name.to_owned(),
        },
    }
}

fn empty_runtime_desc(installs: &[&Install]) -> String {
    if installs.is_empty() {
        return "没有".to_owned();
    }
    let stubs = installs.iter().filter(|i| i.owner.kind == OwnerKind::Stub).count();
    if stubs == installs.len() {
        return "没有。PATH 里只有应用商店占位程序，运行会弹出商店".to_owned();
    }
    let others = installs.len() - stubs;
    if stubs > 0 {
        format!("没有。另有 {others} 份应用自带或项目内副本、{stubs} 个应用商店占位程序，不能直接拿来用")
    } else {
        format!("没有。别的应用自带的有 {} 份，不能拿来用", installs.len())
    }
}

/// 给网页的数据。文字在这里就写好，和命令行说的一样。
fn view(ctx: &Ctx, o: &Overview) -> Value {
    #[cfg(windows)]
    let env_vars = load_windows_env_vars();
    #[cfg(unix)]
    let env_vars = None;
    view_with_env(ctx, o, env_vars, cfg!(unix))
}

/// 各个运行时及其安装来源标签，文字在这里写好。
fn runtimes_view(ctx: &Ctx, o: &Overview) -> Vec<Value> {
    let show = |path: &Path| ctx.show(path);
    Runtime::ALL
        .into_iter()
        .map(|rt| {
            let list: Vec<&Install> = o.installs.iter().filter(|i| i.runtime == rt).collect();
            let empty_desc = empty_runtime_desc(&list);
            let one = |i: &&Install| {
                let (note, broken) = match &i.health {
                    Health::Ok { notes } => {
                        (notes.iter().map(|n| scan::note_text(n)).collect::<Vec<_>>().join("；"), false)
                    }
                    Health::Unverified => ("还没有运行过".into(), false),
                    Health::Broken { reason } => (format!("装坏了：{reason}"), true),
                };
                json!({
                    "version": i.version, "flavor": i.flavor, "owner": owner_label(&i.owner), "ownerKind": i.owner.kind,
                    "root": show(&i.root), "size": i.size, "note": note, "broken": broken, "usable": i.eligible(),
                    "live": o.current.get(&rt) == Some(&i.exe), "idle": needs::idle(i).then_some(adoption_path(i)),
                })
            };
            let live = o.current.contains_key(&rt);
            json!({
                "id": rt.id(), "name": rt.label(), "live": live, "emptyDesc": empty_desc,
                "installs": list.iter().map(one).collect::<Vec<_>>(),
            })
        })
        .collect()
}

fn view_with_env(ctx: &Ctx, o: &Overview, env_vars: Option<Value>, can_rescue: bool) -> Value {
    let show = |path: &Path| ctx.show(path);
    let me = me(ctx, o.attached);
    let spell = |text: &str| cli::spell(text, &me);
    let runtimes = runtimes_view(ctx, o);
    let envs: Vec<Value> = o
        .envs
        .iter()
        .map(|e| {
            let pkgs = e.pkgs.iter().filter(|p| !p.dull());
            let pkgs: Vec<Value> = pkgs.map(|p| json!([p.name, p.version, p.direct, p.size])).collect();
            let (own, shared) = e.size.map_or((None, None), |(own, shared)| (Some(own), Some(shared)));
            json!({
                "kind": e.kind, "runtime": e.runtime.label(), "version": e.version, "name": title(&e.root),
                "root": show(&e.root),
                "exe": e.exe.as_deref().filter(|_| e.reusable).map(|p| ui::CommandDialect::host().call_program(p, &ctx.home)),
                "count": e.count, "pkgs": pkgs, "own": own, "shared": shared, "linked": e.linked, "waste": e.waste,
                "disposable": o.disposable(e),
            })
        })
        .collect();
    let gap = |g: &Gap| {
        let fix = spell(&cli::command(ctx, g, None));
        let easy = g.kind == Miss::Tool && needs::simple(&g.fix);
        let spare =
            g.spare.as_ref().filter(|path| o.installs.iter().any(|i| needs::idle(i) && adoption_path(i) == *path));
        json!({
            "kind": g.kind, "what": g.what, "text": g.text, "dir": g.dir, "place": show(&g.dir),
            "fix": fix, "easy": easy, "spare": spare, "target": install_target(g),
        })
    };
    let projects: Vec<Value> = o
        .projects
        .iter()
        .map(|p| {
            let name = p.root.file_name().map_or_else(|| show(&p.root), |n| n.to_string_lossy().into_owned());
            let gaps: Vec<Value> = p.gaps.iter().map(gap).collect();
            json!({ "name": name, "root": show(&p.root), "repo": show(&p.repo), "at": p.at, "uses": p.uses, "gaps": gaps })
        })
        .collect();
    let lacks: Vec<Value> = o
        .lacks()
        .iter()
        .map(|l| {
            let names: Vec<String> = l.projects.iter().map(|p| show(p)).collect();
            json!({ "gap": gap(&l.gap), "projects": names })
        })
        .collect();
    #[cfg(windows)]
    let orphans = &o.orphans;
    #[cfg(unix)]
    let orphans: &[(PathBuf, PathBuf)] = &[];
    let caches: Vec<Value> = o
        .caches
        .iter()
        .map(|c| {
            json!({
                "dir": c.dir, "place": show(&c.dir), "name": c.name, "size": c.size,
                "fix": spell(&c.fix), "safe": c.safe,
                "copyable": (c.copyable || c.safe) && !c.fix.is_empty(),
            })
        })
        .collect();
    let spares: Vec<Value> = o
        .spares
        .iter()
        .map(|s| {
            json!({
                "spec": s.spec, "dir": s.root, "place": show(&s.root), "size": s.size, "why": s.why,
                "fix": spell(&s.fix), "merge": can_rescue && s.merge,
            })
        })
        .collect();
    let mut findings = json!(o.findings);
    for how in findings.as_array_mut().into_iter().flatten().filter_map(|f| f["fix"].get_mut("how")) {
        *how = spell(how.as_str().unwrap_or_default()).into();
    }
    let tools: Vec<Value> = o
        .tools
        .iter()
        .map(|t| (t.name.clone(), t.file.clone()))
        .chain(ctx.state.told.iter().map(|file| ("其他".to_owned(), file.clone())))
        .map(|(name, file)| {
            let note = agents::stuck(&file);
            json!({ "name": name, "file": file, "place": show(&file), "on": agents::is_on(&file), "note": note })
        })
        .collect();
    let (healthy_text, problems_desc) = if can_rescue {
        (
            "终端、SSH 和 AI 代理用的版本一致，没有发现问题",
            "终端、SSH、AI 代理各自用到的版本对不对，启动脚本有没有互相打架。",
        )
    } else {
        (
            "终端、PowerShell 和 AI 代理用的版本一致，没有发现问题",
            "注册表环境变量、终端与 AI 代理各自用到的版本对不对，配置有没有互相冲突。",
        )
    };
    json!({
        "version": env!("CARGO_PKG_VERSION"), "me": me, "attached": o.attached, "at": o.at, "weighed": o.weighed,
        "canInstall": true, "canRescue": can_rescue,
        "canClean": true, "canAdopt": true, "canPurge": can_rescue,
        "healthyText": healthy_text, "problemsDesc": problems_desc,
        "runtimes": runtimes, "wanting": o.wanting(), "have": o.have, "lack": o.lack, "envs": envs,
        "hidden": o.hidden().into_iter().map(|(name, path)| json!([name, show(path)])).collect::<Vec<_>>(),
        "projects": projects, "lacks": lacks, "caches": caches, "orphans": orphans, "spares": spares, "quarantine": o.quarantine,
        "findings": findings, "env_vars": env_vars,
        "tools": tools, "paste": agents::paste_only(&ctx.home), "prompt": agents::prompt(ctx, o), "history": history(ctx),
    })
}

/// 在 Windows 下只读采集注册表与目录事实，生成“环境变量”页所需的全部预计算视图数据。
#[cfg(windows)]
fn load_windows_env_vars() -> Option<Value> {
    use crate::win::{
        registry::{CMD_AUTORUN_SUBKEY, RegHive, RegRoot, read_env_raw, read_value},
        vars::{AutoRunInput, ESSENTIAL_SYSTEM_DIRS, EnvInput, Scope, expand_percent, normalize_win_path},
    };

    let root = RegRoot::from_env().ok()?;
    let (system, user) = read_env_raw(&root).ok()?;

    const BUILTIN_NAMES: &[&str] = &[
        "SystemRoot",
        "windir",
        "SystemDrive",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "CommonProgramFiles",
        "CommonProgramFiles(x86)",
        "CommonProgramW6432",
        "ALLUSERSPROFILE",
        "ProgramData",
        "PUBLIC",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "HOMEDRIVE",
        "HOMEPATH",
        "USERNAME",
        "COMPUTERNAME",
        "OS",
        "PROCESSOR_ARCHITECTURE",
    ];
    let mut builtin = BTreeMap::new();
    for &name in BUILTIN_NAMES {
        if let Ok(val) = std::env::var(name)
            && !val.is_empty()
        {
            builtin.insert(name.to_owned(), val);
        }
    }
    if !builtin.keys().any(|k| k.eq_ignore_ascii_case("SystemRoot")) {
        builtin.insert("SystemRoot".to_owned(), r"C:\Windows".to_owned());
    }
    if !builtin.keys().any(|k| k.eq_ignore_ascii_case("SystemDrive")) {
        builtin.insert("SystemDrive".to_owned(), "C:".to_owned());
    }

    // 构造一个粗略展开查询表用于收集所有需要核对磁盘状态的绝对路径。
    let lookup = |name: &str| -> Option<String> {
        user.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .or_else(|| system.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)))
            .map(|(_, v)| v.text.clone())
            .or_else(|| builtin.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone()))
    };

    let mut candidates = BTreeSet::new();
    for &essential in ESSENTIAL_SYSTEM_DIRS {
        candidates.insert(expand_percent(essential, &lookup).0);
    }
    for map in [&system, &user] {
        for (k, v) in map {
            if k.eq_ignore_ascii_case("Path") {
                for part in v.text.split(';') {
                    let clean = part.trim().trim_matches('"').trim();
                    if !clean.is_empty() {
                        candidates.insert(clean.to_owned());
                        candidates.insert(expand_percent(clean, &lookup).0);
                    }
                }
            } else if k.eq_ignore_ascii_case("JAVA_HOME") || k.eq_ignore_ascii_case("GOROOT") {
                let clean = v.text.trim().trim_matches('"').trim();
                if !clean.is_empty() {
                    let exp = expand_percent(clean, &lookup).0;
                    candidates.insert(clean.to_owned());
                    if k.eq_ignore_ascii_case("JAVA_HOME") {
                        candidates.insert(format!(r"{}\bin", exp.trim_end_matches(['\\', '/'])));
                    }
                    candidates.insert(exp);
                }
            }
        }
    }

    let mut dirs = BTreeMap::new();
    for cand in candidates {
        // 网络共享可能要等几十秒才超时，每次刷新网页都会卡住，不去碰。
        if !is_win_abs(&cand) || cand.starts_with(r"\\") || cand.starts_with("//") {
            continue;
        }
        let norm = normalize_win_path(&cand);
        if norm.is_empty() || dirs.contains_key(&norm) {
            continue;
        }
        dirs.insert(norm, inspect_win_dir(Path::new(&cand), &cand));
    }

    let mut autoruns = Vec::new();
    for (hive, scope) in [(RegHive::Hklm, Scope::System), (RegHive::Hkcu, Scope::User)] {
        if let Ok(Some(raw)) = read_value(&root, hive, CMD_AUTORUN_SUBKEY, "AutoRun")
            && !raw.text.trim().is_empty()
        {
            let target_exists = inspect_autorun_target(&raw.text, &lookup);
            autoruns.push(AutoRunInput { scope, raw, target_exists });
        }
    }

    let input = EnvInput { system, user, builtin, dirs, autoruns };
    Some(env_vars_view(&input))
}

#[cfg(windows)]
fn is_win_abs(path: &str) -> bool {
    let b = path.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        || path.starts_with(r"\\")
        || path.starts_with("//")
}

/// 只读探测单个目录在磁盘上的事实（绝不执行目录里的任何程序）。
#[cfg(windows)]
fn inspect_win_dir(dir: &Path, raw_expanded: &str) -> crate::win::vars::DirInfo {
    use crate::{owner, win::vars::DirInfo};

    let norm_slash = raw_expanded.replace('/', r"\").trim_end_matches('\\').to_ascii_lowercase();
    let is_unc = norm_slash.starts_with(r"\\");
    let drive_missing = !is_unc && {
        let b = norm_slash.as_bytes();
        b.len() >= 2
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && !Path::new(&format!("{}:\\", b[0] as char)).exists()
    };
    if drive_missing {
        return DirInfo { exists: false, unreachable_drive: true, ..DirInfo::default() };
    }
    let exists = dir.is_dir();
    if !exists {
        return DirInfo { exists: false, unreachable_drive: is_unc, ..DirInfo::default() };
    }
    let is_oracle_javapath = norm_slash.contains(r"\common files\oracle\java\javapath")
        || norm_slash.contains(r"\common files\oracle\java\java8path");
    let is_win_apps_dir = norm_slash.ends_with(r"\microsoft\windowsapps");

    const TRACKED: &[&str] = &[
        "node", "npm", "npx", "corepack", "python", "python3", "pythonw", "pip", "pip3", "py", "java", "javac",
        "javaw", "go", "gofmt", "uv", "pnpm", "yarn", "bun", "conda", "poetry", "mvn", "gradle",
    ];
    let file_present = |p: &Path| {
        fs::metadata(p).map(|m| m.is_file()).or_else(|_| fs::symlink_metadata(p).map(|m| !m.is_dir())).unwrap_or(false)
    };
    let mut commands = Vec::new();
    let mut has_store_stub = false;
    for &cmd in TRACKED {
        let hit = ["exe", "cmd", "bat", "com"]
            .into_iter()
            .map(|ext| dir.join(format!("{cmd}.{ext}")))
            .find(|p| file_present(p));
        if let Some(found) = hit {
            if is_win_apps_dir && matches!(cmd, "python" | "python3") && owner::is_store_stub(&found) {
                has_store_stub = true;
            }
            commands.push(cmd.to_owned());
        }
    }
    DirInfo {
        exists: true,
        unreachable_drive: false,
        commands,
        is_windows_apps: is_win_apps_dir && has_store_stub,
        is_oracle_javapath,
    }
}

/// 保守检查 `cmd.exe AutoRun` 中引用的脚本路径是否已丢失；复杂命令无法可靠提取时返回 `None`。
#[cfg(windows)]
fn inspect_autorun_target(raw: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Option<bool> {
    let (expanded, unresolved) = crate::win::vars::expand_percent(raw, lookup);
    if !unresolved.is_empty() {
        return None;
    }
    let mut paths = Vec::new();
    let mut rest = expanded.as_str();
    while let Some(start) = rest.find('"') {
        let after = &rest[start + 1..];
        let end = after.find('"')?;
        let candidate = after[..end].trim();
        if is_win_abs(candidate) {
            paths.push(candidate.to_owned());
        }
        rest = &after[end + 1..];
    }
    if paths.is_empty() {
        let trimmed = expanded.trim();
        if is_win_abs(trimmed) && !trimmed.contains(['&', '|', '<', '>']) {
            let first = trimmed.split_whitespace().next().unwrap_or_default();
            if is_win_abs(first) {
                paths.push(first.to_owned());
            }
        }
    }
    if paths.is_empty() {
        return None;
    }
    Some(paths.iter().all(|p| Path::new(p).exists()))
}

/// 将 `EnvInput` 纯逻辑分析结果格式化为网页“环境变量”页的全部文字、计数和状态标签。
///
/// 铁律：前端只负责展示这里算好的字符串与标签，绝不在浏览器端做二次计算。
#[cfg(any(windows, test))]
fn env_vars_view(input: &crate::win::vars::EnvInput) -> Value {
    use crate::win::{
        registry::{RegType, RegValue},
        vars::{
            CMD_PATH_LIMIT, DirInfo, EntryStatus, LEGACY_PATH_LIMIT, LOADER_PATH_LIMIT, REQUIRED_PATHEXT, SETX_LIMIT,
            Scope, analyze, contains_percent_var, expand_percent, normalize_win_path,
        },
    };

    let report = analyze(input);
    let badge = |text: String, tone: &str, icon: &str| json!({ "text": text, "tone": tone, "icon": icon });
    let norm_dirs: BTreeMap<String, &DirInfo> =
        input.dirs.iter().map(|(k, info)| (normalize_win_path(k), info)).collect();

    let is_late_hklm_var = |name: &str| {
        [
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
            "CommonProgramFiles",
            "CommonProgramFiles(x86)",
            "CommonProgramW6432",
            "ALLUSERSPROFILE",
            "ProgramData",
            "PUBLIC",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "HOMEDRIVE",
            "HOMEPATH",
            "TEMP",
            "TMP",
        ]
        .iter()
        .any(|late| name.eq_ignore_ascii_case(late))
    };

    // 1. 系统与用户两组 PATH 逐条状态与命令清单。
    let mut sys_entries = Vec::new();
    let mut usr_entries = Vec::new();
    let (mut sys_bad, mut usr_bad) = (0usize, 0usize);

    for entry in &report.entries {
        let info = (!entry.expanded.is_empty())
            .then(|| norm_dirs.get(&normalize_win_path(&entry.expanded)).copied())
            .flatten();
        let is_store_stub_dir = info.is_some_and(|d| d.exists && d.is_windows_apps);
        let is_oracle_dir = info.is_some_and(|d| d.exists && d.is_oracle_javapath);
        // 占位程序被前面的真 Python 挡住，正是该有的样子，不算异常。
        let is_stub_cmd = |cmd: &str| is_store_stub_dir && matches!(cmd, "python" | "python3");
        let stub_blocked = entry.shadowed.iter().any(|s| is_stub_cmd(&s.command));
        let shadowed: Vec<_> = entry.shadowed.iter().filter(|s| !is_stub_cmd(&s.command)).collect();
        let commands: Vec<String> = info
            .filter(|d| d.exists)
            .map(|d| {
                d.commands
                    .iter()
                    .map(|c| {
                        if d.is_windows_apps && matches!(c.as_str(), "python" | "python3") {
                            format!("{c}（商店占位）")
                        } else {
                            c.clone()
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut badges = Vec::new();
        let mut notes = Vec::new();
        let mut abnormal = false;

        match &entry.status {
            EntryStatus::Missing => {
                abnormal = true;
                badges.push(badge("目录已不存在".into(), "danger", "danger"));
            }
            EntryStatus::Duplicate { first_scope, first_index } => {
                abnormal = true;
                badges.push(badge(
                    format!("与{}第 {} 条重复", first_scope.label(), first_index + 1),
                    "warning",
                    "warn",
                ));
            }
            EntryStatus::Empty => {
                abnormal = true;
                badges.push(badge("空条目".into(), "warning", "warn"));
            }
            EntryStatus::Unexpanded { vars, wrong_reg_type: true } => {
                abnormal = true;
                let names = vars.iter().map(|v| format!("%{v}%")).collect::<Vec<_>>().join("、");
                badges.push(badge(format!("REG_SZ 导致 {names} 未展开"), "danger", "danger"));
                notes.push("该 Path 键的类型是 REG_SZ，Windows 不会展开其中的 %变量%，导致路径失效".to_owned());
            }
            EntryStatus::Unexpanded { vars, wrong_reg_type: false } => {
                abnormal = true;
                let names = vars.iter().map(|v| format!("%{v}%")).collect::<Vec<_>>().join("、");
                if entry.scope == Scope::System && vars.iter().any(|v| is_late_hklm_var(v)) {
                    badges.push(badge(format!("时机不对：系统 Path 无法展开 {names}"), "danger", "danger"));
                    notes.push(
                        "Windows 加载系统 HKLM 时用户目录与 ProgramFiles 尚未注入，字面保留导致目录失效".to_owned(),
                    );
                } else {
                    badges.push(badge(format!("{names} 未定义未展开"), "warning", "warn"));
                }
            }
            EntryStatus::Relative => {
                abnormal = true;
                badges.push(badge("相对路径".into(), "danger", "danger"));
                notes.push("会随当前目录变化，进入陌生仓库时有误执行其中程序的风险".to_owned());
            }
            EntryStatus::Unreachable => {
                abnormal = true;
                badges.push(badge("盘符或网络共享未连接".into(), "warning", "warn"));
                notes.push("驱动器或网络共享当前不可用（未插入的移动盘或断开的网络盘），修复时保留不动".to_owned());
            }
            EntryStatus::Ok => {
                if stub_blocked {
                    badges.push(badge("含商店占位 python（已被前面的真 Python 挡住）".into(), "", "info"));
                    notes.push("同目录还有 winget，切勿删除此条目".to_owned());
                } else if is_store_stub_dir {
                    abnormal = true;
                    badges.push(badge("应用商店占位目录".into(), "warning", "warn"));
                    notes.push("含未安装的 python 占位程序（同目录还有 winget，切勿删除此条目）".to_owned());
                } else if is_oracle_dir {
                    abnormal = true;
                    badges.push(badge("Oracle javapath 抢先目录".into(), "warning", "warn"));
                    notes.push("固定排在前面接管 java，不跟随 JAVA_HOME".to_owned());
                }
            }
        }

        if entry.quoted {
            abnormal = true;
            badges.push(badge("带包裹引号".into(), "warning", "warn"));
        }

        if !shadowed.is_empty() {
            abnormal = true;
            let mut grouped: Vec<(Scope, usize, String, bool, bool, Vec<String>)> = Vec::new();
            for s in &shadowed {
                if let Some(found) = grouped.iter_mut().find(|(sc, idx, _, apps, ora, _)| {
                    *sc == s.by_scope
                        && *idx == s.by_index
                        && *apps == s.by_windows_apps
                        && *ora == s.by_oracle_javapath
                }) {
                    found.5.push(s.command.clone());
                } else {
                    grouped.push((
                        s.by_scope,
                        s.by_index,
                        s.by_dir.clone(),
                        s.by_windows_apps,
                        s.by_oracle_javapath,
                        vec![s.command.clone()],
                    ));
                }
            }
            for (by_scope, by_idx, by_dir, by_apps, by_oracle, cmds) in grouped {
                let cmd_list = cmds.join("、");
                if by_apps {
                    badges.push(badge(format!("{cmd_list} 被应用商店占位程序抢先"), "danger", "danger"));
                    notes.push(format!(
                        "排在{}第 {} 条（WindowsApps）后面，输入 {cmd_list} 会弹出应用商店",
                        by_scope.label(),
                        by_idx + 1
                    ));
                } else if by_oracle {
                    badges.push(badge(format!("{cmd_list} 被 Oracle javapath 抢先"), "warning", "warn"));
                    notes.push(format!("被{}第 {} 条（{by_dir}）抢先接管", by_scope.label(), by_idx + 1));
                } else {
                    badges.push(badge(
                        format!("{cmd_list} 被{}第 {} 条抢先", by_scope.label(), by_idx + 1),
                        "warning",
                        "warn",
                    ));
                    notes.push(format!("前面 {by_dir} 已提供同名命令"));
                }
            }
        }

        if !abnormal {
            badges.push(badge("有效".into(), "success", "check"));
        }

        let raw_trimmed = entry.raw.trim();
        let raw_unquoted =
            raw_trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(raw_trimmed).trim();
        let show_expanded =
            !entry.expanded.is_empty() && entry.expanded != raw_trimmed && entry.expanded != raw_unquoted;
        let expanded_text = show_expanded.then(|| format!("展开后：{}", entry.expanded));
        let raw_text =
            if raw_trimmed.is_empty() { "（空条目：连续分号）".to_owned() } else { entry.raw.clone() };
        let copy_path = if !entry.expanded.is_empty() { entry.expanded.clone() } else { raw_unquoted.to_owned() };
        let copy_tip = if copy_path.is_empty() { String::new() } else { format!("复制 {copy_path}") };

        let item = json!({
            "key": format!("{}-{}", entry.scope.label(), entry.index),
            "indexText": format!("#{}", entry.index + 1),
            "rawText": raw_text,
            "expandedText": expanded_text,
            "commandsLead": "提供命令：",
            "commands": commands,
            "badges": badges,
            "notes": notes,
            "abnormal": abnormal,
            "copyPath": copy_path,
            "copyTip": copy_tip,
        });

        match entry.scope {
            Scope::System => {
                if abnormal {
                    sys_bad += 1;
                }
                sys_entries.push(item);
            }
            Scope::User => {
                if abnormal {
                    usr_bad += 1;
                }
                usr_entries.push(item);
            }
        }
    }

    let group_count_text = |total: usize, bad: usize| {
        if total == 0 {
            "无条目".to_owned()
        } else if bad == 0 {
            format!("共 {total} 条 · 全部正常")
        } else {
            format!("共 {total} 条 · 异常 {bad} 条")
        }
    };

    // 2. 系统 Path、用户 Path 与合并生效 PATH 概览卡片。
    fn get_ci<'a>(
        map: &'a BTreeMap<String, crate::win::registry::RegValue>,
        name: &str,
    ) -> Option<&'a crate::win::registry::RegValue> {
        map.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v)
    }
    let sys_raw_path = get_ci(&input.system, "Path");
    let usr_raw_path = get_ci(&input.user, "Path");

    let reg_type_badge = |val: Option<&RegValue>, is_system: bool| -> (Value, bool) {
        match val {
            Some(v) if v.kind == RegType::ExpandSz => (badge("REG_EXPAND_SZ · 正常".into(), "success", "check"), false),
            Some(v) if v.kind == RegType::Sz => {
                if contains_percent_var(&v.text) {
                    (badge("REG_SZ · 类型异常（不展开 %变量%）".into(), "danger", "danger"), true)
                } else {
                    (badge("REG_SZ · 类型异常（应为 REG_EXPAND_SZ）".into(), "warning", "warn"), true)
                }
            }
            Some(v) => (badge(format!("类型异常（{}）", v.kind.to_raw()), "danger", "danger"), true),
            None if is_system => (badge("未设置系统 Path".into(), "danger", "danger"), true),
            None => (badge("未单独设置".into(), "", ""), false),
        }
    };

    let scope_len_status = |len: usize| -> (Value, String, bool) {
        let cmd_floor = CMD_PATH_LIMIT + 1; // 8192
        if len >= LOADER_PATH_LIMIT {
            (
                badge("触及 32600 崩溃线".into(), "danger", "danger"),
                format!("已达 {len} / {LOADER_PATH_LIMIT} 字符，会导致 Win32 子进程报 0xC0000017 崩溃"),
                true,
            )
        } else if len >= cmd_floor {
            (
                badge("触发 8192 cmd 归零".into(), "danger", "danger"),
                format!(
                    "已达 {len} / {cmd_floor} 字符，cmd.exe 会将整条 PATH 清空归零 · 距 {LOADER_PATH_LIMIT} 崩溃线余 {} 字符",
                    LOADER_PATH_LIMIT - len
                ),
                true,
            )
        } else if len > LEGACY_PATH_LIMIT {
            (
                badge("超过 2047 阈值".into(), "warning", "warn"),
                format!(
                    "超出 {LEGACY_PATH_LIMIT} 旧面板上限 {} 字符 · 距 {cmd_floor} cmd 归零余 {} 字符 · 距 {LOADER_PATH_LIMIT} 崩溃线余 {} 字符",
                    len - LEGACY_PATH_LIMIT,
                    cmd_floor - len,
                    LOADER_PATH_LIMIT - len
                ),
                true,
            )
        } else if (SETX_LIMIT - 1..=SETX_LIMIT).contains(&len) {
            (
                badge("疑似 setx 1024 截断".into(), "danger", "danger"),
                format!(
                    "恰好 {len} 字符，吻合 setx 1024 硬截断特征 · 距 {LEGACY_PATH_LIMIT} 余 {} 字符",
                    LEGACY_PATH_LIMIT - len
                ),
                true,
            )
        } else if len > SETX_LIMIT {
            (
                badge("长度正常（禁 setx）".into(), "success", "check"),
                format!(
                    "距 {LEGACY_PATH_LIMIT} 阈值余 {} 字符 · 距 {cmd_floor} cmd 归零余 {} 字符 · 距 {LOADER_PATH_LIMIT} 崩溃线余 {} 字符",
                    LEGACY_PATH_LIMIT - len,
                    cmd_floor - len,
                    LOADER_PATH_LIMIT - len
                ),
                false,
            )
        } else {
            (
                badge("长度安全".into(), "success", "check"),
                format!(
                    "距 {LEGACY_PATH_LIMIT} 阈值余 {} 字符 · 距 {cmd_floor} cmd 归零余 {} 字符 · 距 {LOADER_PATH_LIMIT} 崩溃线余 {} 字符",
                    LEGACY_PATH_LIMIT - len,
                    cmd_floor - len,
                    LOADER_PATH_LIMIT - len
                ),
                false,
            )
        }
    };

    let combined_len_status = |len: usize| -> (Value, String, bool) {
        let cmd_floor = CMD_PATH_LIMIT + 1;
        if len >= LOADER_PATH_LIMIT {
            (
                badge("触及 32600 进程崩溃线".into(), "danger", "danger"),
                format!("合并后 {len} 字符（上限约 {LOADER_PATH_LIMIT}），新启动子进程会直接报 0xC0000017 崩溃"),
                true,
            )
        } else if len >= cmd_floor {
            (
                badge("触发 8192 cmd 归零".into(), "danger", "danger"),
                format!(
                    "合并后 {len} 字符（>= {cmd_floor}），cmd.exe 会把整条 PATH 清空归零 · 距 {LOADER_PATH_LIMIT} 崩溃线余 {} 字符",
                    LOADER_PATH_LIMIT - len
                ),
                true,
            )
        } else if len > LEGACY_PATH_LIMIT {
            (
                badge("超过 2047 · cmd 正常".into(), "warning", "warn"),
                format!(
                    "距 {cmd_floor} cmd 归零余 {} 字符 · 距 {LOADER_PATH_LIMIT} 进程崩溃余 {} 字符（已超 {LEGACY_PATH_LIMIT} 面板阈值）",
                    cmd_floor - len,
                    LOADER_PATH_LIMIT - len
                ),
                true,
            )
        } else {
            (
                badge("远低于断崖阈值".into(), "success", "check"),
                format!(
                    "距 {LEGACY_PATH_LIMIT} 阈值余 {} 字符 · 距 {cmd_floor} cmd 归零余 {} 字符 · 距 {LOADER_PATH_LIMIT} 进程崩溃余 {} 字符",
                    LEGACY_PATH_LIMIT - len,
                    cmd_floor - len,
                    LOADER_PATH_LIMIT - len
                ),
                false,
            )
        }
    };

    let (sys_type_badge, sys_type_bad) = reg_type_badge(sys_raw_path, true);
    let (usr_type_badge, usr_type_bad) = reg_type_badge(usr_raw_path, false);
    let (sys_len_badge, sys_len_detail, sys_len_bad) = scope_len_status(report.system_path_len);
    let (usr_len_badge, usr_len_detail, usr_len_bad) = scope_len_status(report.user_path_len);
    let (eff_len_badge, eff_len_detail, eff_len_bad) = combined_len_status(report.effective_path_len);

    let scopes = vec![
        json!({
            "id": "system",
            "title": "系统 Path（HKLM）",
            "regTypeBadge": sys_type_badge,
            "lengthText": format!("{} 字符", report.system_path_len),
            "thresholdBadge": sys_len_badge,
            "thresholdDetail": sys_len_detail,
            "entryCountText": group_count_text(sys_entries.len(), sys_bad),
        }),
        json!({
            "id": "user",
            "title": "用户 Path（HKCU）",
            "regTypeBadge": usr_type_badge,
            "lengthText": format!("{} 字符", report.user_path_len),
            "thresholdBadge": usr_len_badge,
            "thresholdDetail": usr_len_detail,
            "entryCountText": group_count_text(usr_entries.len(), usr_bad),
        }),
        json!({
            "id": "effective",
            "title": "合并生效 PATH",
            "regTypeBadge": badge("系统在前 · 用户在后".into(), "", ""),
            "lengthText": format!("{} 字符", report.effective_path_len),
            "thresholdBadge": eff_len_badge,
            "thresholdDetail": eff_len_detail,
            "entryCountText": format!("新终端实际生效 {} 个目录", report.effective_dirs.len()),
        }),
    ];

    // 3. 6 个关键运行时环境变量：JAVA_HOME、GOROOT、PYTHONHOME、PATHEXT、NODE_OPTIONS、cmd AutoRun。
    let lookup_var = |name: &str, scope: Scope| -> Option<String> {
        if name.eq_ignore_ascii_case("SystemRoot") || name.eq_ignore_ascii_case("windir") {
            return input
                .builtin
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("SystemRoot"))
                .map(|(_, v)| v.clone())
                .or_else(|| Some(r"C:\Windows".to_owned()));
        }
        if name.eq_ignore_ascii_case("SystemDrive") {
            return input
                .builtin
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("SystemDrive"))
                .map(|(_, v)| v.clone())
                .or_else(|| Some("C:".to_owned()));
        }
        if scope == Scope::User
            && let Some((_, v)) = get_ci(&input.user, name).map(|v| (name, v))
        {
            return Some(v.text.clone());
        }
        if let Some(v) = get_ci(&input.system, name) {
            return Some(v.text.clone());
        }
        (scope == Scope::User)
            .then(|| input.builtin.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone()))
            .flatten()
    };

    let pick_effective = |name: &str| -> Option<(Scope, &RegValue, &'static str)> {
        let u = get_ci(&input.user, name);
        let s = get_ci(&input.system, name);
        match (u, s) {
            (Some(uv), Some(_)) => Some((Scope::User, uv, "用户 HKCU（覆盖系统）")),
            (Some(uv), None) => Some((Scope::User, uv, "用户 HKCU")),
            (None, Some(sv)) => Some((Scope::System, sv, "系统 HKLM")),
            (None, None) => None,
        }
    };

    let mut key_vars = Vec::new();
    let mut key_var_alerts = 0usize;
    let first_path_java = report.entries.iter().find_map(|e| {
        if !matches!(e.status, EntryStatus::Ok) || e.expanded.is_empty() {
            return None;
        }
        let norm = normalize_win_path(&e.expanded);
        let info = norm_dirs.get(&norm)?;
        (info.exists && info.commands.iter().any(|c| c.eq_ignore_ascii_case("java"))).then_some((
            e.scope,
            e.index,
            e.expanded.as_str(),
            norm,
            info.is_oracle_javapath,
        ))
    });

    // 3.1 JAVA_HOME & 3.2 GOROOT
    for (var_name, empty_ok_note) in [
        ("JAVA_HOME", ("", "", "未设置", "Maven、Gradle 编译依赖 JAVA_HOME 定位 JDK")),
        ("GOROOT", ("success", "check", "正常（无需设置）", "Go 自带编译期路径，不设 GOROOT 最稳妥")),
    ] {
        match pick_effective(var_name) {
            None => {
                let (tone, icon, st, note) = empty_ok_note;
                key_vars.push(json!({
                    "name": var_name, "scopeText": "", "valueText": "未设置",
                    "badge": badge(st.into(), tone, icon), "note": note, "rawCopy": "", "copyTip": "",
                }));
            }
            Some((_scope, raw, scope_label)) if raw.text.trim().is_empty() => {
                let (tone, icon, st, note) = empty_ok_note;
                key_vars.push(json!({
                    "name": var_name, "scopeText": scope_label, "valueText": "（空字符串）",
                    "badge": badge(st.into(), tone, icon), "note": note, "rawCopy": "", "copyTip": "",
                }));
            }
            Some((scope, raw, scope_label)) => {
                let trimmed = raw.text.trim();
                let quoted = trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"');
                let unquoted = trimmed.trim_matches('"').trim();
                let wrong_type = !raw.kind.expands_vars() && contains_percent_var(unquoted);
                let (expanded, unresolved) = if raw.kind.expands_vars() {
                    expand_percent(unquoted, &|n| lookup_var(n, scope))
                } else {
                    (unquoted.to_owned(), Vec::new())
                };
                let norm = normalize_win_path(&expanded);
                let ends_bin = norm.ends_with(r"\bin");
                let dead = !wrong_type
                    && unresolved.is_empty()
                    && norm_dirs.get(&norm).is_some_and(|d| !d.exists && !d.unreachable_drive);

                let (b, note, is_bad) = if wrong_type {
                    (
                        badge("REG_SZ 未展开 %变量%".into(), "danger", "danger"),
                        "注册表类型为 REG_SZ，里面的 %变量% 不会被系统展开".to_owned(),
                        true,
                    )
                } else if dead {
                    (
                        badge("指向的目录已不存在".into(), "danger", "danger"),
                        format!("目标目录 {expanded} 已不存在，会导致命令或构建直接报错"),
                        true,
                    )
                } else if ends_bin {
                    (
                        badge("误指向了 bin 子目录".into(), "warning", "warn"),
                        format!("{var_name} 应指向安装根目录，不能带末尾 \\bin"),
                        true,
                    )
                } else if quoted {
                    (
                        badge("带有包裹引号".into(), "warning", "warn"),
                        "环境变量值自带双引号会导致批处理拼接路径时语法破裂".to_owned(),
                        true,
                    )
                } else if !unresolved.is_empty() {
                    (
                        badge("含有未展开变量".into(), "warning", "warn"),
                        format!("未能展开：{}", unresolved.join("、")),
                        true,
                    )
                } else if var_name == "GOROOT" {
                    (
                        badge("已手动指定".into(), "warning", "warn"),
                        "多版本切换时若与实际 go.exe 版本不一致，会导致编译报错".to_owned(),
                        false,
                    )
                } else {
                    let java_bin_norm = format!(r"{norm}\bin");
                    let missing_bin_java = norm_dirs.get(&java_bin_norm).is_some_and(|d| {
                        (!d.exists && !d.unreachable_drive)
                            || (d.exists && !d.commands.iter().any(|c| c.eq_ignore_ascii_case("java")))
                    });
                    if missing_bin_java {
                        (
                            badge(r"缺少 bin\java.exe".into(), "danger", "danger"),
                            format!(r"{expanded} 下没有 bin\java.exe，Maven、Gradle 编译会失败"),
                            true,
                        )
                    } else if let Some((by_scope, by_idx, by_dir, by_norm, by_oracle)) = &first_path_java
                        && *by_norm != java_bin_norm
                    {
                        let who = if *by_oracle {
                            format!("{}第 {} 条 Oracle javapath（{by_dir}）", by_scope.label(), by_idx + 1)
                        } else {
                            format!("{}第 {} 条（{by_dir}）", by_scope.label(), by_idx + 1)
                        };
                        (
                            badge("被 PATH 抢先".into(), "warning", "warn"),
                            format!(
                                "终端里敲 java 实际命中的是{who}，而 Maven、Gradle 编译看这里的 JAVA_HOME，两边用的不是同一份 JDK"
                            ),
                            true,
                        )
                    } else {
                        (badge("正常".into(), "success", "check"), String::new(), false)
                    }
                };
                if is_bad {
                    key_var_alerts += 1;
                }
                let shown = if expanded != trimmed && !expanded.is_empty() {
                    format!("{trimmed}（展开后：{expanded}）")
                } else {
                    trimmed.to_owned()
                };
                key_vars.push(json!({
                    "name": var_name, "scopeText": scope_label, "valueText": shown,
                    "badge": b, "note": note, "rawCopy": trimmed, "copyTip": format!("复制 {var_name}"),
                }));
            }
        }
    }

    // 3.3 PYTHONHOME
    match pick_effective("PYTHONHOME") {
        Some((_, raw, scope_label)) if !raw.text.trim().is_empty() => {
            key_var_alerts += 1;
            let val = raw.text.trim();
            key_vars.push(json!({
                "name": "PYTHONHOME", "scopeText": scope_label, "valueText": val,
                "badge": badge("危险：全局污染".into(), "danger", "danger"),
                "note": "全局设置 PYTHONHOME 会让其他版本的 Python 启动时因找不到 encodings 标准库而直接崩溃",
                "rawCopy": val, "copyTip": "复制 PYTHONHOME",
            }));
        }
        _ => {
            key_vars.push(json!({
                "name": "PYTHONHOME", "scopeText": "", "valueText": "未设置",
                "badge": badge("正常".into(), "success", "check"),
                "note": "保持未设置即可，避免跨版本污染标准库路径",
                "rawCopy": "", "copyTip": "",
            }));
        }
    }

    // 3.4 PATHEXT
    match pick_effective("PATHEXT") {
        Some((scope, raw, scope_label)) => {
            let val = raw.text.trim();
            let exts: Vec<String> =
                val.split(';').map(|s| s.trim().to_ascii_uppercase()).filter(|s| !s.is_empty()).collect();
            let missing: Vec<&str> =
                REQUIRED_PATHEXT.iter().copied().filter(|req| !exts.iter().any(|e| e == req)).collect();
            let (b, note, is_bad) = if !missing.is_empty() {
                let why = if scope == Scope::User {
                    "用户在 HKCU 设置 PATHEXT 会直接覆盖系统值（不会拼接），导致基础可执行后缀丢失"
                } else {
                    "核心可执行扩展名缺失，不带后缀的命令将无法运行"
                };
                (badge(format!("缺少 {}", missing.join("、")), "danger", "danger"), why.to_owned(), true)
            } else if scope == Scope::User {
                (
                    badge("用户变量覆盖系统值".into(), "warning", "warn"),
                    "PATHEXT 不与系统变量拼接，当前完全以用户 HKCU 的值为准".to_owned(),
                    true,
                )
            } else {
                (badge("正常".into(), "success", "check"), String::new(), false)
            };
            if is_bad {
                key_var_alerts += 1;
            }
            key_vars.push(json!({
                "name": "PATHEXT", "scopeText": scope_label,
                "valueText": if val.is_empty() { "（空字符串）" } else { val },
                "badge": b, "note": note, "rawCopy": val, "copyTip": "复制 PATHEXT",
            }));
        }
        None => {
            key_var_alerts += 1;
            key_vars.push(json!({
                "name": "PATHEXT", "scopeText": "", "valueText": "未设置",
                "badge": badge("注册表缺失".into(), "warning", "warn"),
                "note": "未在注册表找到 PATHEXT，建议恢复系统默认值 .COM;.EXE;.BAT;.CMD;...",
                "rawCopy": "", "copyTip": "",
            }));
        }
    }

    // 3.5 NODE_OPTIONS
    match pick_effective("NODE_OPTIONS") {
        Some((_, raw, scope_label)) if !raw.text.trim().is_empty() => {
            let val = raw.text.trim();
            let unclosed_quote = val.chars().filter(|&c| c == '"').count() % 2 != 0;
            let fatal_flag = val.contains("--version") || val.contains(" -v") || unclosed_quote;
            let risky = fatal_flag
                || val.contains("openssl-legacy-provider")
                || val.contains("--require")
                || val.contains("-r ")
                || val.contains("--import")
                || val.contains("--inspect");
            let (b, note) = if fatal_flag {
                key_var_alerts += 1;
                (
                    badge("非法参数或引号未闭合".into(), "danger", "danger"),
                    "会让本机所有 node、npm、npx 一启动即以退出码 9 失败".to_owned(),
                )
            } else if risky {
                key_var_alerts += 1;
                (
                    badge("全局参数有兼容隐患".into(), "danger", "danger"),
                    "对所有 Node 进程生效；不兼容版本或预加载脚本缺失时 node 会直接以退出码 9 报错退出".to_owned(),
                )
            } else {
                (badge("已全局设置".into(), "warning", "warn"), "会对本机启动的每一个 Node.js 进程生效".to_owned())
            };
            key_vars.push(json!({
                "name": "NODE_OPTIONS", "scopeText": scope_label, "valueText": val,
                "badge": b, "note": note, "rawCopy": val, "copyTip": "复制 NODE_OPTIONS",
            }));
        }
        _ => {
            key_vars.push(json!({
                "name": "NODE_OPTIONS", "scopeText": "", "valueText": "未设置",
                "badge": badge("正常".into(), "success", "check"),
                "note": "", "rawCopy": "", "copyTip": "",
            }));
        }
    }

    // 3.6 cmd AutoRun
    let active_autoruns: Vec<_> = input.autoruns.iter().filter(|a| !a.raw.text.trim().is_empty()).collect();
    if active_autoruns.is_empty() {
        key_vars.push(json!({
            "name": "cmd AutoRun", "scopeText": "", "valueText": "未设置",
            "badge": badge("正常".into(), "success", "check"),
            "note": "", "rawCopy": "", "copyTip": "",
        }));
    } else {
        let broken = active_autoruns.iter().any(|a| a.target_exists == Some(false));
        let scope_text = active_autoruns
            .iter()
            .map(|a| if a.scope == Scope::System { "系统 HKLM" } else { "用户 HKCU" })
            .collect::<Vec<_>>()
            .join(" + ");
        let val = active_autoruns.iter().map(|a| a.raw.text.trim()).collect::<Vec<_>>().join(" ； ");
        let (b, note) = if broken {
            key_var_alerts += 1;
            (
                badge("钩子文件已不存在".into(), "danger", "danger"),
                "指向的启动脚本已被卸载删除，每次打开 cmd 或跑批处理都会报错".to_owned(),
            )
        } else {
            (
                badge("已配置启动钩子".into(), "warning", "warn"),
                "每次启动 cmd.exe（含非交互 cmd /c）都会先执行该命令".to_owned(),
            )
        };
        key_vars.push(json!({
            "name": "cmd AutoRun", "scopeText": scope_text, "valueText": val,
            "badge": b, "note": note, "rawCopy": val, "copyTip": "复制 AutoRun",
        }));
    }

    let total_entries = sys_entries.len() + usr_entries.len();
    let total_bad_entries = sys_bad + usr_bad;
    let meta_alerts = usize::from(sys_type_bad)
        + usize::from(usr_type_bad)
        + usize::from(sys_len_bad || usr_len_bad || eff_len_bad)
        + usize::from(!report.missing_system_dirs.is_empty());
    let alert_count = total_bad_entries + key_var_alerts + meta_alerts;

    let missing_system_alert = (!report.missing_system_dirs.is_empty()).then(|| {
        format!(
            "系统 Path 缺少基本目录：{}。会导致 ping、where、powershell 等系统命令找不到。",
            report.missing_system_dirs.join("、")
        )
    });

    let summary_text = if alert_count == 0 {
        format!("共核对系统与用户两处 {total_entries} 条 PATH 目录及 6 项关键变量，类型正常、长度安全。")
    } else {
        let mut parts = Vec::new();
        if total_bad_entries > 0 {
            parts.push(format!("{total_bad_entries} 条异常 PATH 目录"));
        }
        let other = key_var_alerts + meta_alerts;
        if other > 0 {
            parts.push(format!("{other} 项类型、长度或变量隐患"));
        }
        format!("共核对 {total_entries} 条 PATH 目录，发现 {}（只读展示，不修改注册表）。", parts.join("、"))
    };

    let (nav_badge, nav_alert) = if alert_count > 0 {
        (alert_count.to_string(), true)
    } else if total_entries > 0 {
        (total_entries.to_string(), false)
    } else {
        (String::new(), false)
    };

    let groups = vec![
        json!({
            "id": "system",
            "title": "系统环境变量 Path（HKLM · 排在前面优先生效）",
            "countText": group_count_text(sys_entries.len(), sys_bad),
            "emptyText": "系统 Path 没有条目",
            "noBadText": "系统 Path 没有异常条目",
            "entries": sys_entries,
        }),
        json!({
            "id": "user",
            "title": "用户环境变量 Path（HKCU · 排在系统 Path 之后）",
            "countText": group_count_text(usr_entries.len(), usr_bad),
            "emptyText": "用户未单独设置 Path",
            "noBadText": "用户 Path 没有异常条目",
            "entries": usr_entries,
        }),
    ];

    json!({
        "summaryText": summary_text,
        "missingSystemAlert": missing_system_alert,
        "navBadge": nav_badge,
        "navAlert": nav_alert,
        "alertCount": alert_count,
        "filterAllLabel": format!("全部 {total_entries}"),
        "filterBadLabel": format!("只看异常 {total_bad_entries}"),
        "keyVarsHint": "除 Path 外，用户变量会直接覆盖同名系统变量",
        "scopes": scopes,
        "keyVars": key_vars,
        "groups": groups,
    })
}

/// 环境叫什么名字。`.venv`、`.work/venv` 这样的，用所在的项目来称呼。
fn title(root: &Path) -> String {
    let vague = |name: &str| name.starts_with('.') || ["venv", "env", "lib", "global", "install"].contains(&name);
    let mut names = root.ancestors().filter_map(|p| p.file_name()?.to_str());
    names.find(|name| !vague(name)).map_or_else(|| root.display().to_string(), str::to_owned)
}

fn history(ctx: &Ctx) -> Vec<Value> {
    let list = Journal::open(ctx.layout.journal()).list().unwrap_or_default();
    let step = |s: &Step| json!([ctx.show(s.path()), s.why()]);
    let swaps = |r: &crate::journal::Record| -> BTreeMap<String, String> {
        let place = |exe: &Option<PathBuf>| exe.as_ref().map_or("没有".into(), |exe| ctx.show(exe));
        let text = |(a, b): &(Option<PathBuf>, Option<PathBuf>)| format!("{} → {}", place(a), place(b));
        r.defaults.iter().map(|(rt, swap)| (rt.label().to_owned(), text(swap))).collect()
    };
    let one = |r: &crate::journal::Record| {
        let steps: Vec<Value> = r.steps.iter().map(step).collect();
        json!({ "id": r.id, "title": r.title, "status": r.status, "steps": steps, "defaults": swaps(r) })
    };
    // 最近的在前。
    list.iter().rev().map(one).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 会碰到 COM 或尚未合并的平台原语（会 panic 再被接住）的测试排队跑：Windows 上它们并发加载 shell32 与
    /// dbghelp 时偶尔会卡在加载器锁上。
    fn serial() -> MutexGuard<'static, ()> {
        static SERIAL: Mutex<()> = Mutex::new(());
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn hub() -> Arc<Hub> {
        let (asks, _) = channel();
        Arc::new(Hub { token: "secret".into(), asks, state: Mutex::default(), bell: Condvar::new() })
    }

    /// 向一个临时的服务发一个请求，返回整段回答。
    fn ask(hub: &Arc<Hub>, text: &str) -> Result<String> {
        ask_with_peer(hub, text, false)
    }

    fn ask_with_peer(hub: &Arc<Hub>, text: &str, foreign_peer: bool) -> Result<String> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut client = TcpStream::connect(listener.local_addr()?)?;
        client.write_all(text.as_bytes())?;
        client.shutdown(std::net::Shutdown::Write)?;
        let (server, _) = listener.accept()?;
        let _ = answer_with_peer(hub, server, foreign_peer);
        let mut out = String::new();
        // Windows 上服务端不读完就关闭连接会发 RST，客户端读到的是“连接被重置”，等同于什么都没收到。
        client.set_read_timeout(Some(Duration::from_secs(10)))?;
        let _ = client.read_to_string(&mut out);
        Ok(out)
    }

    #[test]
    fn nothing_can_be_read_or_done_without_the_token() -> Result<()> {
        let _serial = serial();
        let hub = hub();
        let page = ask(&hub, "GET / HTTP/1.1\r\n\r\n")?;
        assert!(page.starts_with("HTTP/1.1 200") && page.contains("Content-Security-Policy: default-src 'none'"));
        for path in ["overview", "state", "have", "do", "scan", "bye", "quit"] {
            for token in ["", "X-Token: secreT\r\n", "X-Token: secret1\r\n", "Cookie: token=secret\r\n"] {
                let out = ask(&hub, &format!("POST /api/{path} HTTP/1.1\r\n{token}Content-Length: 2\r\n\r\n{{}}"))?;
                assert!(out.starts_with("HTTP/1.1 403"), "{path} {token}: {out}");
            }
        }
        assert!(!hub.lock().quit);
        let ok = ask(&hub, "POST /api/quit HTTP/1.1\r\nx-token: secret\r\nContent-Length: 2\r\n\r\n{}")?;
        assert!(ok.starts_with("HTTP/1.1 200") && hub.lock().quit, "{ok}");
        Ok(())
    }

    #[test]
    fn foreign_peer_connections_are_rejected_fail_closed() -> Result<()> {
        let _serial = serial();
        // Windows 上 OpenProcess 遇到其他账户返回 ERROR_ACCESS_DENIED (5)，sys::peer_uid 返回 Some(u32::MAX)。
        assert!(peer_is_foreign(Some(u32::MAX), 1), "ERROR_ACCESS_DENIED 哨兵值必须拒绝");
        assert!(peer_is_foreign(Some(2), 1), "其他普通账户必须拒绝");
        assert!(!peer_is_foreign(Some(1), 1), "当前账户本人允许访问");
        assert!(!peer_is_foreign(Some(0), 1), "root / SYSTEM 允许访问");
        assert!(!peer_is_foreign(None, 1), "短连接已关闭时保持兼容");

        let hub = hub();
        for req in [
            "GET / HTTP/1.1\r\n\r\n",
            "GET /proof/0123456789abcdef0123456789abcdef HTTP/1.1\r\n\r\n",
            "POST /api/quit HTTP/1.1\r\nX-Token: secret\r\nContent-Length: 2\r\n\r\n{}",
        ] {
            let out = ask_with_peer(&hub, req, true)?;
            assert!(out.is_empty(), "跨账户连接即使带了令牌也必须直接断开：{req} -> {out}");
        }
        assert!(!hub.lock().quit);
        Ok(())
    }

    #[test]
    fn the_token_is_never_shown_to_a_stranger_on_the_port() -> Result<()> {
        let _serial = serial();
        let serve = |reply: fn(&Arc<Hub>, TcpStream)| -> Result<(Running, Running, thread::JoinHandle<()>)> {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let port = listener.local_addr()?.port();
            let at = |token: &str| Running { port, token: token.into(), version: String::new(), supplement: false };
            let server = thread::spawn(move || {
                if let Ok((stream, _)) = listener.accept() {
                    reply(&hub(), stream);
                }
            });
            Ok((at("secret"), at("another"), server))
        };
        let honest = |hub: &Arc<Hub>, stream: TcpStream| {
            let _ = answer(hub, stream);
        };
        let (me, _, server) = serve(honest)?;
        assert!(me.ours());
        let _ = server.join();
        let (_, other, server) = serve(honest)?;
        assert!(!other.ours(), "同一个账户的另一个服务，令牌不同");
        let _ = server.join();
        // 什么都答应的冒牌货：既过不了关，也没有收到令牌。
        let (me, _, server) = serve(|_, mut stream| {
            let mut seen = [0; 4096];
            let n = stream.read(&mut seen).unwrap_or(0);
            assert!(!String::from_utf8_lossy(&seen[..n]).contains("secret"));
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
        })?;
        assert!(!me.ours());
        let _ = server.join();
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn step_two_does_not_enable_rescue_or_merge() {
        for act in ["rescue", "plan", "merge", "purge"] {
            assert!(!supported_action(act));
        }
        for act in ["adopt", "install", "fresh", "cache", "tool", "orphan"] {
            assert!(supported_action(act));
        }
        let mut gap = Gap {
            kind: Miss::Runtime,
            dir: r"D:\中文 目录".into(),
            what: "Node.js 22".into(),
            text: String::new(),
            fix: "codamend install node@22".into(),
            spare: None,
        };
        let target = install_target(&gap);
        gap.what = "Python 3.12".into();
        assert_ne!(install_target(&gap), target);
    }

    #[test]
    fn environments_are_named_after_their_project() {
        for (root, name) in [("/w/shop/.venv", "shop"), ("/w/shop/.work/venv", "shop"), ("/w/envs/torch", "torch")] {
            assert_eq!(title(Path::new(root)), name);
        }
    }

    #[test]
    fn broken_requests_are_dropped() -> Result<()> {
        let _serial = serial();
        let hub = hub();
        for text in [
            "",
            "\r\n\r\n",
            "GET",
            "POST /api/bye HTTP/1.1\r\nX-Token: secret\r\nContent-Length: 99999999999\r\n\r\n",
            "POST /api/bye HTTP/1.1\r\nX-Token: secret\r\nContent-Length: -1\r\n\r\n",
            "POST /api/bye HTTP/1.1\r\nX-Token: secret\r\nContent-Length: 50\r\n\r\n{}",
        ] {
            assert_eq!(ask(&hub, text)?, "", "{text:?}");
        }
        assert!(ask(&hub, "GET /../etc/passwd HTTP/1.1\r\n\r\n")?.starts_with("HTTP/1.1 404"));
        assert!(ask(&hub, "GET /api/overview HTTP/1.1\r\n\r\n")?.starts_with("HTTP/1.1 404"));
        Ok(())
    }

    #[test]
    fn windows_env_vars_view_precomputes_all_path_statuses_lengths_owners_and_readonly_flags() -> Result<()> {
        let _serial = serial();
        use crate::{
            version::Version,
            win::{
                registry::RegValue,
                vars::{AutoRunInput, DirInfo, EnvInput, Scope},
            },
        };

        let home = sys::temp_dir("web-view");
        let ctx = Ctx::at(&home);

        let mk_install = |rt: Runtime, ver: &str, dir: &str, kind: OwnerKind, owner_name: &str| -> Result<Install> {
            let root = home.join(dir);
            let mut sample = Install::sample(rt, ver, &root);
            sample.version = Version::parse(rt, ver).context("无效版本")?;
            sample.owner = Owner { kind, name: owner_name.to_owned(), remove: None };
            Ok(sample)
        };

        let o = Overview {
            installs: vec![
                mk_install(Runtime::Node, "22.11.0", "n-winget", OwnerKind::Manager, "winget")?,
                mk_install(Runtime::Node, "20.18.0", "n-scoop", OwnerKind::Manager, "scoop")?,
                mk_install(Runtime::Node, "20.11.0", "n-nvm", OwnerKind::Manager, "nvm-windows")?,
                mk_install(Runtime::Node, "18.20.0", "n-fnm", OwnerKind::Manager, "fnm")?,
                mk_install(Runtime::Node, "18.19.0", "n-volta", OwnerKind::Manager, "volta")?,
                mk_install(Runtime::Python, "3.13.1", "p-pymgr", OwnerKind::Manager, "Python 安装管理器")?,
                mk_install(Runtime::Python, "3.12.6", "p-choco", OwnerKind::Manager, "chocolatey")?,
                mk_install(Runtime::Python, "3.11.9", "p-uv", OwnerKind::Manager, "uv")?,
                mk_install(Runtime::Python, "3.10.14", "p-conda", OwnerKind::Manager, "conda")?,
                mk_install(Runtime::Java, "21.0.5", "j-msi", OwnerKind::System, "官方安装包")?,
                mk_install(Runtime::Go, "1.23.4", "g-zip", OwnerKind::Standalone, "独立安装")?,
            ],
            ..Overview::default()
        };

        let ok_dir = |cmds: &[&str]| DirInfo {
            exists: true,
            commands: cmds.iter().map(|c| (*c).to_owned()).collect(),
            ..DirInfo::default()
        };
        let mut dirs = BTreeMap::from([
            (r"C:\Windows\system32".to_owned(), ok_dir(&["cmd", "ping", "where"])),
            (r"C:\Windows".to_owned(), ok_dir(&[])),
            (r"C:\Windows\System32\Wbem".to_owned(), ok_dir(&[])),
            (r"C:\Windows\System32\WindowsPowerShell\v1.0".to_owned(), ok_dir(&["powershell"])),
            (
                r"C:\Common Files\Oracle\Java\javapath".to_owned(),
                DirInfo { exists: true, commands: vec!["java".into()], is_oracle_javapath: true, ..DirInfo::default() },
            ),
            (r"C:\Program Files\Java\jdk-21\bin".to_owned(), ok_dir(&["java", "javac"])),
            (r"C:\Program Files\nodejs".to_owned(), ok_dir(&["node", "npm"])),
            (r"C:\Deleted\OldSdk\bin".to_owned(), DirInfo { exists: false, ..DirInfo::default() }),
            (
                r"C:\Users\Alice\AppData\Local\Microsoft\WindowsApps".to_owned(),
                DirInfo { exists: true, commands: vec!["python".into()], is_windows_apps: true, ..DirInfo::default() },
            ),
            (r"C:\Users\Alice\AppData\Local\Programs\Python\Python312".to_owned(), ok_dir(&["python", "pip"])),
            (
                r"Z:\OfflineShare\bin".to_owned(),
                DirInfo { exists: false, unreachable_drive: true, ..DirInfo::default() },
            ),
            (r"C:\Dead\Jdk".to_owned(), DirInfo { exists: false, ..DirInfo::default() }),
            (r"C:\Dead\Go".to_owned(), DirInfo { exists: false, ..DirInfo::default() }),
        ]);

        let builtin = BTreeMap::from([
            ("SystemRoot".to_owned(), r"C:\Windows".to_owned()),
            ("USERPROFILE".to_owned(), r"C:\Users\Alice".to_owned()),
            ("LOCALAPPDATA".to_owned(), r"C:\Users\Alice\AppData\Local".to_owned()),
            ("ProgramFiles".to_owned(), r"C:\Program Files".to_owned()),
        ]);

        // 1. 校验 REG_SZ 告警 + 超过 2047 阈值 + 全部逐条 PATH 状态与 6 个关键变量。
        let pad_2100 = format!("C:\\{}", "x".repeat(2060));
        dirs.insert(pad_2100.clone(), ok_dir(&[]));
        let sys_path = format!(
            r#"%SystemRoot%\system32;C:\Common Files\Oracle\Java\javapath;"C:\Program Files\nodejs";C:\Program Files\Java\jdk-21\bin;C:\Deleted\OldSdk\bin;%ProgramFiles%\late;;{pad_2100}"#
        );
        let input = EnvInput {
            system: BTreeMap::from([
                // 系统用 ExpandSz 测时机不对（%ProgramFiles%）与 >2047 阈值；用户用 REG_SZ 测类型告警！
                ("Path".to_owned(), RegValue::expand_sz(sys_path)),
                ("JAVA_HOME".to_owned(), RegValue::sz(r"C:\Dead\Jdk")),
                ("GOROOT".to_owned(), RegValue::sz(r"C:\Dead\Go")),
            ]),
            user: BTreeMap::from([
                (
                    "Path".to_owned(),
                    RegValue::sz(
                        r"C:\Program Files\nodejs;%LOCALAPPDATA%\Microsoft\WindowsApps;C:\Users\Alice\AppData\Local\Programs\Python\Python312;.\rel-bin;Z:\OfflineShare\bin",
                    ),
                ),
                ("PATHEXT".to_owned(), RegValue::sz(".PY")),
                ("PYTHONHOME".to_owned(), RegValue::sz(r"C:\Python27")),
                ("NODE_OPTIONS".to_owned(), RegValue::sz("--openssl-legacy-provider")),
            ]),
            builtin: builtin.clone(),
            dirs: dirs.clone(),
            autoruns: vec![AutoRunInput {
                scope: Scope::User,
                raw: RegValue::sz(r#""C:\Removed\conda_hook.bat""#),
                target_exists: Some(false),
            }],
        };

        let ev = env_vars_view(&input);
        let serialized = serde_json::to_string(&ev)?;

        // 运行时安装来源中文标签完整性
        let runtimes = runtimes_view(&ctx, &o);
        let owners: BTreeSet<String> = runtimes
            .iter()
            .flat_map(|r| r["installs"].as_array().into_iter().flatten())
            .filter_map(|i| i["owner"].as_str().map(str::to_owned))
            .collect();
        for expected_owner in [
            "winget",
            "Scoop",
            "Chocolatey",
            "官方安装包",
            "Python 安装管理器",
            "uv",
            "nvm-windows",
            "fnm",
            "Volta",
            "conda",
            "独立目录",
        ]
        .into_iter()
        .filter(|_| cfg!(windows))
        {
            assert!(owners.contains(expected_owner), "缺少运行时来源标签 {expected_owner}，实际：{owners:?}");
        }
        if cfg!(unix) {
            assert!(owners.contains("独立安装") && owners.contains("scoop"), "Linux 上原样显示：{owners:?}");
        }

        // 环境变量页各项状态与阈值文案完整存在
        for expected_text in [
            "REG_EXPAND_SZ · 正常",
            "REG_SZ · 类型异常（不展开 %变量%）",
            "超过 2047 阈值",
            "系统 Path 缺少基本目录",
            "有效",
            "Oracle javapath 抢先目录",
            "带包裹引号",
            "java 被 Oracle javapath 抢先",
            "目录已不存在",
            "时机不对：系统 Path 无法展开 %ProgramFiles%",
            "空条目",
            "与系统第 3 条重复",
            "REG_SZ 导致 %LOCALAPPDATA% 未展开",
            "相对路径",
            "盘符或网络共享未连接",
            "JAVA_HOME",
            "GOROOT",
            "PYTHONHOME",
            "危险：全局污染",
            "PATHEXT",
            "缺少 .COM、.EXE、.BAT、.CMD",
            "NODE_OPTIONS",
            "cmd AutoRun",
            "钩子文件已不存在",
        ] {
            assert!(serialized.contains(expected_text), "环境变量页 JSON 缺少预期预计算文案：{expected_text}");
        }

        // 展开后路径与原始写法相同时绝不重复渲染 expandedText
        let sys_group_entries = ev["groups"][0]["entries"].as_array().context("缺少系统条目")?;
        assert_eq!(sys_group_entries[0]["rawText"], r"%SystemRoot%\system32");
        assert_eq!(sys_group_entries[0]["expandedText"], r"展开后：C:\Windows\system32");
        assert!(sys_group_entries[1]["expandedText"].is_null(), "字面路径未变化时 expandedText 应为空");

        // 2. 单独校验 WindowsApps 应用商店占位抢先真 Python + 8192 cmd 归零线 + 32600 进程崩溃线。
        let pad_8300 = format!("C:\\{}", "m".repeat(8250));
        let pad_32700 = format!("D:\\{}", "n".repeat(32650));
        let mut dirs2 = dirs;
        dirs2.insert(pad_8300.clone(), ok_dir(&[]));
        dirs2.insert(pad_32700.clone(), ok_dir(&[]));

        let ev_8192 = env_vars_view(&EnvInput {
            system: BTreeMap::from([("Path".into(), RegValue::expand_sz(r"%SystemRoot%\system32"))]),
            user: BTreeMap::from([(
                "Path".into(),
                RegValue::expand_sz(format!(
                    r"%LOCALAPPDATA%\Microsoft\WindowsApps;%LOCALAPPDATA%\Programs\Python\Python312;{pad_8300}"
                )),
            )]),
            builtin: builtin.clone(),
            dirs: dirs2.clone(),
            autoruns: Vec::new(),
        });
        let s_8192 = ev_8192.to_string();
        assert!(s_8192.contains("python 被应用商店占位程序抢先"), "{s_8192}");
        assert!(s_8192.contains("触发 8192 cmd 归零"), "{s_8192}");

        // 真 Python 排在 WindowsApps 前面是该有的样子：占位目录不算异常，也不说 python 被抢先。
        let ev_ok = env_vars_view(&EnvInput {
            system: BTreeMap::from([("Path".into(), RegValue::expand_sz(r"%SystemRoot%\system32"))]),
            user: BTreeMap::from([(
                "Path".into(),
                RegValue::expand_sz(r"%LOCALAPPDATA%\Programs\Python\Python312;%LOCALAPPDATA%\Microsoft\WindowsApps"),
            )]),
            builtin: builtin.clone(),
            dirs: dirs2.clone(),
            autoruns: Vec::new(),
        });
        let apps = &ev_ok["groups"][1]["entries"][1];
        assert_eq!(apps["abnormal"], false, "{apps}");
        assert!(apps.to_string().contains("已被前面的真 Python 挡住"), "{apps}");

        let ev_32600 = env_vars_view(&EnvInput {
            system: BTreeMap::from([("Path".into(), RegValue::expand_sz(pad_32700))]),
            user: BTreeMap::new(),
            builtin,
            dirs: dirs2,
            autoruns: Vec::new(),
        });
        let s_32600 = ev_32600.to_string();
        assert!(s_32600.contains("触及 32600 进程崩溃线"), "{s_32600}");

        // 补缺与接管分开，Windows 只允许在命令行复核隔离区。
        let data = view_with_env(&ctx, &o, Some(ev.clone()), false);
        let linux_data = view_with_env(&ctx, &o, None, true);
        for flag in ["canInstall", "canClean", "canAdopt"] {
            assert_eq!(data[flag], true, "{flag}");
            assert_eq!(linux_data[flag], true, "{flag}");
        }
        for flag in ["canRescue", "canPurge"] {
            assert_eq!(data[flag], false, "{flag}");
            assert_eq!(linux_data[flag], true, "{flag}");
        }
        assert_eq!(data["env_vars"], ev);
        assert_eq!(data["runtimes"], Value::Array(runtimes));
        assert!(linux_data["env_vars"].is_null() && linux_data["canRescue"] == true);

        let _ = fs::remove_dir_all(home);
        Ok(())
    }

    fn is_emoji_char(c: char) -> bool {
        let u = c as u32;
        (0x1F300..=0x1FAFF).contains(&u)
            || (0x2600..=0x27BF).contains(&u)
            || (0xFE00..=0xFE0F).contains(&u)
            || u == 0x200D
    }

    #[test]
    fn static_web_assets_obey_csp_and_coda_rules_without_inline_code_or_emojis() {
        for &(route, _, content) in PAGE {
            if route == "/licenses.txt" {
                continue;
            }
            let lower = content.to_ascii_lowercase();
            for forbidden in ["onclick=", "onchange=", "onsubmit=", "onload=", "onerror=", "onmouseover=", "style="] {
                assert!(!lower.contains(forbidden), "{route} 含有违反 CSP 的内联属性 {forbidden}");
            }
            if route != "/icon.svg" {
                // SVG 命名空间只是标识符，不会发请求。
                let rest = lower.replace("http://www.w3.org/2000/svg", "");
                assert!(!rest.contains("http://") && !rest.contains("https://"), "{route} 不得包含任何外链地址");
            }
            if let Some(emoji) = content.chars().find(|&c| is_emoji_char(c)) {
                panic!("{route} 含有违反 Coda 规范的 emoji 字符：U+{:04X}", emoji as u32);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_start_menu_lnk_has_magic_header_target_and_journal_record() -> Result<()> {
        let _serial = serial();
        use crate::journal::Record;

        let sandbox = sys::temp_dir("web-lnk");
        let fake_home = sandbox.join("Alice 张");
        fs::create_dir_all(&fake_home)?;
        let ctx = Ctx::at(&fake_home);
        let program = ctx.layout.program();
        if let Some(dir) = program.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&program, b"MZ")?;

        // 只在 $env:TEMP 沙盒内生成和校验 .lnk，绝不触碰真实开始菜单。
        let real_menu_lnk = win_lnk::start_menu_lnk_path(&ctx);
        let real_existed_before = real_menu_lnk.exists();

        let staged_lnk = sandbox.join("staged").join("codamend.lnk");
        let target_lnk = sandbox.join("Start Menu").join("Programs").join("codamend.lnk");
        let want = win_lnk::desired_spec(&ctx);
        win_lnk::write_shell_link(&staged_lnk, &want)?;

        let raw_bytes = fs::read(&staged_lnk)?;
        assert!(raw_bytes.len() > 76, ".lnk 长度应大于 76 字节头");
        assert_eq!(&raw_bytes[..4], &[0x4C, 0x00, 0x00, 0x00], ".lnk 魔数必须为 4C 00 00 00");
        assert_eq!(
            &raw_bytes[4..20],
            &[0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
            ".lnk 头必须携带 CLSID_ShellLink"
        );

        let loaded = win_lnk::read_shell_link(&staged_lnk)?;
        assert!(
            loaded.target.display().to_string().to_ascii_lowercase().ends_with(r"\system32\conhost.exe"),
            "快捷方式目标应指向 System32\\conhost.exe，实际：{}",
            loaded.target.display()
        );
        assert_eq!(loaded.arguments, format!("--headless \"{}\" open", program.display()));
        assert_eq!(loaded.working_dir, fake_home);
        assert_eq!(loaded.icon_path, program);
        assert_eq!(loaded.icon_index, 0);
        assert_eq!(loaded.description, "看清本机有什么、缺什么");

        // 校验配合 Journal 的 Step::Move 记账结构可完整序列化并在撤销时移走目标 .lnk。
        let step = win_lnk::build_pin_step(&ctx, staged_lnk.clone(), &target_lnk);
        let record = Record {
            id: "20261227-153000".to_owned(),
            title: "放进开始菜单".to_owned(),
            purging: false,
            status: Status::Done,
            steps: vec![step],
            defaults: BTreeMap::new(),
        };
        let record_json = serde_json::to_string_pretty(&record)?;
        let decoded: Record = serde_json::from_str(&record_json)?;
        assert_eq!(decoded.title, "放进开始菜单");
        assert!(matches!(&decoded.steps[0], Step::Move { from, to, .. } if from == &staged_lnk && to == &target_lnk));

        // 实测 pin_to_path 记账落位、重复固定幂等与 Journal::undo 完整撤除目标 .lnk。
        assert!(win_lnk::pin_to_path(&ctx, &target_lnk)?);
        assert!(target_lnk.is_file());
        assert!(!win_lnk::pin_to_path(&ctx, &target_lnk)?, "重复固定应当幂等跳过");
        let journal = Journal::open(ctx.layout.journal());
        let mut list = journal.list()?;
        assert_eq!(list.len(), 1);
        let half = journal.reopen(&mut list[0]);
        let _ = journal.undo(&mut list[0], half)?;
        assert_eq!(list[0].status, Status::Undone);
        assert!(!target_lnk.exists(), "undo 后目标 .lnk 应当被干净撤除");

        assert_eq!(real_menu_lnk.exists(), real_existed_before, "单测绝不能改动本机真实开始菜单");
        let _ = fs::remove_dir_all(sandbox);
        Ok(())
    }

    #[test]
    fn env_vars_java_home_preempted_and_caches_copyable_flag_and_open_lock_work() -> Result<()> {
        use crate::{
            clean::Cache,
            win::{
                registry::RegValue,
                vars::{DirInfo, EnvInput},
            },
        };

        let ok_dir = |cmds: &[&str]| DirInfo {
            exists: true,
            commands: cmds.iter().map(|s| (*s).to_owned()).collect(),
            ..DirInfo::default()
        };
        let dirs = BTreeMap::from([
            (r"C:\Windows\system32".to_owned(), ok_dir(&[])),
            (r"C:\Program Files\Microsoft\jdk-21\bin".to_owned(), ok_dir(&["java", "javac"])),
            (r"C:\Program Files\Java\jdk1.8.0_202".to_owned(), ok_dir(&[])),
            (r"C:\Program Files\Java\jdk1.8.0_202\bin".to_owned(), ok_dir(&["java", "javac"])),
        ]);
        let builtin = BTreeMap::from([("SystemRoot".to_owned(), r"C:\Windows".to_owned())]);

        // 1) 系统 PATH 第 1 条 Microsoft JDK 21 抢先了 JAVA_HOME (jdk1.8.0_202)：必须标警告“被 PATH 抢先”，不能标绿色“正常”。
        let preempted = env_vars_view(&EnvInput {
            system: BTreeMap::from([
                (
                    "Path".to_owned(),
                    RegValue::expand_sz(
                        r"C:\Program Files\Microsoft\jdk-21\bin;%SystemRoot%\system32;C:\Program Files\Java\jdk1.8.0_202\bin",
                    ),
                ),
                ("JAVA_HOME".to_owned(), RegValue::sz(r"C:\Program Files\Java\jdk1.8.0_202")),
            ]),
            user: BTreeMap::new(),
            builtin: builtin.clone(),
            dirs: dirs.clone(),
            autoruns: Vec::new(),
        });
        let jh_preempted = &preempted["keyVars"][0];
        assert_eq!(jh_preempted["name"], "JAVA_HOME");
        assert_eq!(jh_preempted["badge"]["text"], "被 PATH 抢先");
        assert_eq!(jh_preempted["badge"]["tone"], "warning");
        assert!(jh_preempted["note"].as_str().unwrap_or_default().contains(r"C:\Program Files\Microsoft\jdk-21\bin"));

        // 当 PATH 首条 java 正是 JAVA_HOME\bin 时恢复为“正常”。
        let aligned = env_vars_view(&EnvInput {
            system: BTreeMap::from([
                (
                    "Path".to_owned(),
                    RegValue::expand_sz(
                        r"C:\Program Files\Java\jdk1.8.0_202\bin;%SystemRoot%\system32;C:\Program Files\Microsoft\jdk-21\bin",
                    ),
                ),
                ("JAVA_HOME".to_owned(), RegValue::sz(r"C:\Program Files\Java\jdk1.8.0_202")),
            ]),
            user: BTreeMap::new(),
            builtin,
            dirs,
            autoruns: Vec::new(),
        });
        assert_eq!(aligned["keyVars"][0]["badge"]["text"], "正常");
        assert_eq!(aligned["keyVars"][0]["badge"]["tone"], "success");

        // 安全缓存可清理，Maven 只显示原因。
        let sandbox = sys::temp_dir("web-cache-lock");
        let ctx = Ctx::at(&sandbox);
        let o = Overview {
            caches: vec![
                Cache {
                    dir: sandbox.join("bun-cache"),
                    name: "Bun 下载缓存".into(),
                    fix: "if (Test-Path -LiteralPath '\\\\?\\C:\\c') { Remove-Item -LiteralPath '\\\\?\\C:\\c' -Recurse -Force }".into(),
                    safe: true,
                    copyable: true,
                    size: 100 << 20,
                },
                Cache {
                    dir: sandbox.join(".m2/repository"),
                    name: "Maven 本地仓库".into(),
                    fix: "其中自己 mvn install 的包无法重新下载，只删确定不要的".into(),
                    safe: false,
                    copyable: false,
                    size: 200 << 20,
                },
            ],
            ..Default::default()
        };
        #[cfg(windows)]
        {
            let mut legacy = serde_json::to_value(&o)?;
            legacy["caches"][0]["safe"] = false.into();
            legacy["caches"][0].as_object_mut().context("缺缓存项")?.remove("copyable");
            legacy.as_object_mut().context("缺总览")?.remove("supplement");
            state::write_json(&ctx.layout.overview(), &legacy)?;
            assert!(Overview::cached(&ctx).caches.is_empty());
            let current = Overview { supplement: true, ..o.clone() };
            current.save(&ctx)?;
            let snapshot = Overview::cached(&ctx);
            assert_eq!(snapshot.caches.len(), 1);
            assert!(!snapshot.caches[0].copyable && !snapshot.caches[0].safe);
        }
        let v_step2 = view_with_env(&ctx, &o, None, false);
        assert_eq!(v_step2["caches"][0]["safe"], true);
        assert_eq!(v_step2["caches"][0]["copyable"], true);
        assert_eq!(v_step2["caches"][1]["safe"], false);
        assert_eq!(v_step2["caches"][1]["copyable"], false);

        // 3) `open.lock` 文件锁：一个实例持有时，另一方尝试非阻塞获取立即失败，释放后立即可重新获取。
        fs::create_dir_all(&ctx.layout.root)?;
        let lock_path = ctx.layout.root.join("open.lock");
        let guard1 = sys::lock(&lock_path)?.context("首次获取 open.lock 应成功")?;
        assert!(sys::lock_now(&lock_path).is_none(), "持有 open.lock 期间并发抢锁必须被互斥拦截");
        drop(guard1);
        assert!(sys::lock_now(&lock_path).is_some(), "释放 open.lock 后新实例立即可获取锁");

        let _ = fs::remove_dir_all(sandbox);
        Ok(())
    }
}
