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
    clean::{self, Used},
    cli, doctor,
    journal::{Journal, Status, Step},
    model::{Health, Runtime},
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
    let note = ctx.layout.open();
    let noted = |note: &Path| state::read_json::<Running>(note, "").ok().flatten();
    let mut patience = 0;
    if let Some(old) = noted(&note).filter(Running::ours) {
        if old.version == env!("CARGO_PKG_VERSION") {
            present(&old, quiet);
            return Ok(());
        }
        // 升级之后，旧版本的那个让位。等它把端口空出来：远程用的人转发的就是那个端口。
        if old.quit() {
            patience = 30;
        }
    }
    fs::create_dir_all(&ctx.layout.root).with_context(|| format!("无法创建 {}", ctx.layout.root.display()))?;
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
    let me = Running { port, token: sys::random()?, version: env!("CARGO_PKG_VERSION").into() };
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
    let weigh = last.weighed.is_empty() || stale.is_none_or(|age| age.as_secs() > FRESH);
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
    if ask.weigh.is_empty() {
        return Ok(());
    }
    let used = Used::gather(&ctx, &facts);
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

fn answer(hub: &Arc<Hub>, stream: TcpStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    // 令牌万一被同一台机器上的别人看到，也连不进来。root 本来就什么都能看，端口转发也可能用它的身份。
    let peer = sys::peer_uid(stream.local_addr()?, stream.peer_addr()?);
    if peer.is_some_and(|uid| uid != 0 && uid != sys::euid()) {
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

/// 没有接入时，`codamend` 还不在 PATH 里，照抄的命令要写全。
fn me(ctx: &Ctx, attached: bool) -> String {
    if attached { "codamend".to_owned() } else { ctx.arg(&ctx.layout.program()) }
}

/// 网页上的按钮能做的事，只有这些。参数必须是盘点结果里已有的，不接受别的。
fn act(hub: &Arc<Hub>, body: &Value) -> Result<u64> {
    let ctx = Ctx::load()?;
    ctx.refuse_sudo()?;
    let (act, arg) = (body["act"].as_str().unwrap_or_default(), body["arg"].as_str().unwrap_or_default());
    let (o, env) = {
        let s = hub.lock();
        (s.overview.clone(), s.env.clone())
    };
    let place = Path::new(arg);
    let own = |args: &[&str]| {
        let mut cmd = Command::new(ctx.layout.program());
        cmd.args(args).env("NO_COLOR", "1").env("CODAMEND_HOME", &ctx.layout.root);
        cmd
    };
    // 别的工具自己的命令，在用户终端的环境里运行。有的工具发现没人在看，就会等着确认。
    let shell = |text: &str| {
        let mut cmd = sys::tool("sh");
        cmd.args(["-c", text]).env_clear().envs(&env).env("NO_COLOR", "1").env("CI", "1");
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
                    let wanted = |g: &&Gap| g.kind == Miss::Runtime && g.dir == place;
                    let gap = o.projects.iter().flat_map(|p| &p.gaps).find(wanted).context("没有这个项目")?;
                    let mut cmd = own(&["install"]);
                    cmd.current_dir(&gap.dir);
                    (format!("安装 {}", gap.what), cmd)
                }
            };
            cmd.args((act == "fresh").then_some("--fresh"));
            (title, cmd)
        }
        "adopt" => {
            let i = o.installs.iter().find(|i| i.root == place && needs::idle(i)).context("没有这份安装")?;
            let mut cmd = own(&["adopt", "--"]);
            cmd.arg(&i.root);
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
        "cache" => {
            let cache = o.caches.iter().find(|c| c.dir == place).context("没有这块缓存")?;
            // 命令现查，不信缓存文件里写着的。
            let fix = clean::command(&ctx, &cache.dir, &env, &|cmd| o.call(&ctx, &env, cmd));
            let fix = fix.filter(|_| cache.safe).context("这块缓存不能一键清理")?;
            again.weigh.insert(Part::Caches);
            (format!("清理 {}", cache.name), shell(&fix))
        }
        "tool" => {
            let wanted = |g: &&Gap| g.kind == Miss::Tool && g.what == arg;
            let gap = o.projects.iter().flat_map(|p| &p.gaps).find(wanted).context("没有项目要用它")?;
            if !needs::simple(&gap.fix) {
                bail!("它要你自己来装");
            }
            (format!("安装 {}", gap.what), shell(&gap.fix))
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

/// 给网页的数据。文字在这里就写好，和命令行说的一样。
fn view(ctx: &Ctx, o: &Overview) -> Value {
    let show = |path: &Path| ctx.show(path);
    let me = me(ctx, o.attached);
    let spell = |text: &str| cli::spell(text, &me);
    let runtimes: Vec<Value> = Runtime::ALL
        .into_iter()
        .map(|rt| {
            let list = o.installs.iter().filter(|i| i.runtime == rt);
            let one = |i: &crate::model::Install| {
                let (note, broken) = match &i.health {
                    Health::Ok { notes } => {
                        (notes.iter().map(|n| scan::note_text(n)).collect::<Vec<_>>().join("；"), false)
                    }
                    Health::Unverified => ("还没有运行过".into(), false),
                    Health::Broken { reason } => (format!("装坏了：{reason}"), true),
                };
                json!({
                    "version": i.version, "flavor": i.flavor, "owner": i.owner.name, "root": show(&i.root),
                    "size": i.size, "note": note, "broken": broken, "usable": i.eligible(),
                    "live": o.current.get(&rt) == Some(&i.exe), "idle": needs::idle(i).then_some(&i.root),
                })
            };
            let live = o.current.contains_key(&rt);
            json!({ "id": rt.id(), "name": rt.label(), "live": live, "installs": list.map(one).collect::<Vec<_>>() })
        })
        .collect();
    let envs: Vec<Value> = o
        .envs
        .iter()
        .map(|e| {
            let pkgs = e.pkgs.iter().filter(|p| !p.dull());
            let pkgs: Vec<Value> = pkgs.map(|p| json!([p.name, p.version, p.direct, p.size])).collect();
            let (own, shared) = e.size.map_or((None, None), |(own, shared)| (Some(own), Some(shared)));
            json!({
                "kind": e.kind, "runtime": e.runtime.label(), "version": e.version, "name": title(&e.root),
                "root": show(&e.root), "exe": e.exe.as_deref().filter(|_| e.reusable).map(|p| ctx.arg(p)),
                "count": e.count, "pkgs": pkgs, "own": own, "shared": shared, "linked": e.linked, "waste": e.waste,
                "disposable": o.disposable(e),
            })
        })
        .collect();
    let gap = |g: &Gap| {
        json!({
            "kind": g.kind, "what": g.what, "text": g.text, "dir": g.dir, "place": show(&g.dir),
            "fix": spell(&cli::command(ctx, g, None)), "easy": needs::simple(&g.fix),
            "spare": g.spare,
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
    let caches: Vec<Value> = o
        .caches
        .iter()
        .map(|c| json!({ "dir": c.dir, "place": show(&c.dir), "name": c.name, "size": c.size, "fix": c.fix, "safe": c.safe }))
        .collect();
    let spares: Vec<Value> = o
        .spares
        .iter()
        .map(|s| {
            json!({
                "spec": s.spec, "dir": s.root, "place": show(&s.root), "size": s.size, "why": s.why,
                "fix": spell(&s.fix), "merge": s.merge,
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
    json!({
        "version": env!("CARGO_PKG_VERSION"), "me": me, "attached": o.attached, "at": o.at, "weighed": o.weighed,
        "runtimes": runtimes, "wanting": o.wanting(), "have": o.have, "lack": o.lack, "envs": envs,
        "hidden": o.hidden().into_iter().map(|(name, path)| json!([name, show(path)])).collect::<Vec<_>>(),
        "projects": projects, "lacks": lacks, "caches": caches, "spares": spares, "quarantine": o.quarantine,
        "findings": findings,
        "tools": tools, "paste": agents::paste_only(&ctx.home), "prompt": agents::prompt(ctx, o), "history": history(ctx),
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
    let step = |s: &Step| {
        let (Step::Write { why, .. } | Step::Link { why, .. } | Step::Move { why, .. }) = s;
        json!([ctx.show(s.path()), why])
    };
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

    fn hub() -> Arc<Hub> {
        let (asks, _) = channel();
        Arc::new(Hub { token: "secret".into(), asks, state: Mutex::default(), bell: Condvar::new() })
    }

    /// 向一个临时的服务发一个请求，返回整段回答。
    fn ask(hub: &Arc<Hub>, text: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client.write_all(text.as_bytes()).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let (server, _) = listener.accept().unwrap();
        let _ = answer(hub, server);
        let mut out = String::new();
        client.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn nothing_can_be_read_or_done_without_the_token() {
        let hub = hub();
        let page = ask(&hub, "GET / HTTP/1.1\r\n\r\n");
        assert!(page.starts_with("HTTP/1.1 200") && page.contains("Content-Security-Policy: default-src 'none'"));
        for path in ["overview", "state", "have", "do", "scan", "bye", "quit"] {
            for token in ["", "X-Token: secreT\r\n", "X-Token: secret1\r\n", "Cookie: token=secret\r\n"] {
                let out = ask(&hub, &format!("POST /api/{path} HTTP/1.1\r\n{token}Content-Length: 2\r\n\r\n{{}}"));
                assert!(out.starts_with("HTTP/1.1 403"), "{path} {token}: {out}");
            }
        }
        assert!(!hub.lock().quit);
        let ok = ask(&hub, "POST /api/quit HTTP/1.1\r\nx-token: secret\r\nContent-Length: 2\r\n\r\n{}");
        assert!(ok.starts_with("HTTP/1.1 200") && hub.lock().quit, "{ok}");
    }

    #[test]
    fn the_token_is_never_shown_to_a_stranger_on_the_port() {
        let serve = |reply: fn(&Arc<Hub>, TcpStream)| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let at = |token: &str| Running { port, token: token.into(), version: String::new() };
            let server = thread::spawn(move || reply(&hub(), listener.accept().unwrap().0));
            (at("secret"), at("another"), server)
        };
        let honest = |hub: &Arc<Hub>, stream: TcpStream| answer(hub, stream).unwrap();
        let (me, _, server) = serve(honest);
        assert!(me.ours());
        server.join().unwrap();
        let (_, other, server) = serve(honest);
        assert!(!other.ours(), "同一个账户的另一个服务，令牌不同");
        server.join().unwrap();
        // 什么都答应的冒牌货：既过不了关，也没有收到令牌。
        let (me, _, server) = serve(|_, mut stream| {
            let mut seen = [0; 4096];
            let n = stream.read(&mut seen).unwrap();
            assert!(!String::from_utf8_lossy(&seen[..n]).contains("secret"));
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").unwrap();
        });
        assert!(!me.ours());
        server.join().unwrap();
    }

    #[test]
    fn environments_are_named_after_their_project() {
        for (root, name) in [("/w/shop/.venv", "shop"), ("/w/shop/.work/venv", "shop"), ("/w/envs/torch", "torch")] {
            assert_eq!(title(Path::new(root)), name);
        }
    }

    #[test]
    fn broken_requests_are_dropped() {
        let hub = hub();
        for text in [
            "",
            "\r\n\r\n",
            "GET",
            "POST /api/bye HTTP/1.1\r\nX-Token: secret\r\nContent-Length: 99999999999\r\n\r\n",
            "POST /api/bye HTTP/1.1\r\nX-Token: secret\r\nContent-Length: -1\r\n\r\n",
            "POST /api/bye HTTP/1.1\r\nX-Token: secret\r\nContent-Length: 50\r\n\r\n{}",
        ] {
            assert_eq!(ask(&hub, text), "", "{text:?}");
        }
        assert!(ask(&hub, "GET /../etc/passwd HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404"));
        assert!(ask(&hub, "GET /api/overview HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404"));
    }
}
