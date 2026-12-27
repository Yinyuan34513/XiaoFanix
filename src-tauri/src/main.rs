// XiaoFanix — 小梵桌宠的 Tauri v2 桌面外壳（Linux x86-64 / Windows）。
//
// 设计：前端沿用 XiaoFan-Pet 的同一套离线播放器（desktop/roam/player.mjs → player.js），
// 通过注入脚本 shim/roam.js 把播放器期望的 `window.roam`（原 Electron preload 接口）
// 映射到本文件的 #[tauri::command] 与 `roam` 事件；本文件负责窗口定位、点击穿透、
// 托盘菜单、爱心邀请窗口、选落脚点窗口、空闲计时与设置持久化。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{
  menu::{CheckMenuItem, ContextMenu, Menu, MenuItem, PredefinedMenuItem, Submenu},
  tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
  AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, WebviewUrl,
  WebviewWindow, WebviewWindowBuilder, Wry,
};
use xiaofanix_lib::config::{At, Config, ConfigStore};
use xiaofanix_lib::store::Store;
use xiaofanix_lib::xfpk::Archive;

const MARGIN: f64 = 78.0;
const GROUND: f64 = 1315.0;
const STAGE: f64 = 1440.0;

const ROAM_SHIM: &str = include_str!("../shim/roam.js");
const INVITE_SHIM: &str = include_str!("../shim/invite.js");
const CHOOSE_SHIM: &str = include_str!("../shim/choose.js");
const GESTURES: &str = include_str!("../../desktop/roam/gestures.json");
const TRAY_PNG: &[u8] = include_bytes!("../icons/tray.png");

struct Shared(Arc<Mutex<Roam>>);

struct Roam {
  selftest: bool,
  fallback: bool,
  w: f64,
  volume: i64,
  dialogues: bool,
  react: bool,
  auto_sleep: bool,
  intro: bool,
  on_top: bool,
  mode: String,
  label: String,
  at: Option<(f64, f64)>,
  /// 主屏工作区（逻辑坐标）：x, y, width, height
  area: (f64, f64, f64, f64),
  can_hit: bool,
  ready: bool,
  invitation: bool,
  panel: bool,
  panel_gen: u64,
  answer: String,
  config: Arc<ConfigStore>,
}

impl Roam {
  fn napping(&self) -> bool {
    matches!(self.label.as_str(), "打哈欠" | "睡着了" | "打盹中")
  }
  fn can_turn(&self) -> bool {
    self.label.starts_with("步行 ·") || ["可灵漫步", "可灵 · 转身起步", "可灵 · 向右走"].contains(&self.label.as_str())
  }
}

fn emit(app: &AppHandle, key: &str, p: Value) {
  let _ = app.emit("roam", json!([key, p]));
}

fn bound(x: f64, y: f64, area: (f64, f64, f64, f64), w: f64) -> (f64, f64) {
  let clamp = |a: f64, lo: f64, hi: f64| a.max(lo).min(hi).round();
  (
    clamp(x, area.0 + 0.49 * w, area.0 + area.2 - 0.49 * w),
    clamp(y, area.1 + 0.89 * w, area.1 + area.3),
  )
}

/// 把锚点（脚底坐标）换算成窗口左上角并同步窗口位置与尺寸。
fn place_at_anchor(app: &AppHandle, st: &Roam) {
  let (Some((ax, ay)), Some(win)) = (st.at, app.get_webview_window("main")) else {
    return;
  };
  let x = (ax - st.w / 2.0).round();
  let y = (ay - (st.w * GROUND) / STAGE).round() - MARGIN;
  let _ = win.set_position(LogicalPosition::new(x, y));
  let _ = win.set_size(LogicalSize::new(st.w, st.w + 2.0 * MARGIN));
}

fn prefs_dir(selftest: bool) -> PathBuf {
  let base = std::env::var_os("XDG_CONFIG_HOME")
    .map(PathBuf::from)
    .filter(|p| p.is_absolute())
    .unwrap_or_else(|| dirs_home().join(".config"));
  base.join(if selftest { "xiaofanix-check" } else { "xiaofanix" })
}

fn dirs_home() -> PathBuf {
  std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

fn snapshot(st: &Roam) -> Config {
  Config {
    w: st.w,
    volume: st.volume,
    dialogues: st.dialogues,
    react: st.react,
    auto_sleep: st.auto_sleep,
    intro: st.intro,
    on_top: st.on_top,
    mode: st.mode.clone(),
    at: st.at.map(|(x, y)| At { x, y }),
  }
}

/// 配置写入走 ConfigStore：只更新内存并标脏，后台线程 350 ms 去抖后原子落盘。
fn remember(app: &AppHandle, st: &Roam) {
  if st.selftest || st.at.is_none() {
    return;
  }
  st.config.set(snapshot(st));
  queue_tray_sync(app);
}

fn sync_tray(app: &AppHandle, st: &Roam) {
  if let Some(tray) = app.tray_by_id("tray") {
    let menu = if st.fallback { fallback_menu(app) } else { build_menu(app, st) };
    if let Ok(menu) = menu {
      let _ = tray.set_menu(Some(menu));
    }
  }
}

/// 惰性刷新托盘菜单：短时间内的多次状态变化合并成一次重建，并切回主线程操作 GTK 菜单。
fn queue_tray_sync(app: &AppHandle) {
  static PENDING: AtomicBool = AtomicBool::new(false);
  if PENDING.swap(true, Ordering::SeqCst) {
    return;
  }
  let app = app.clone();
  let _ = std::thread::Builder::new().name("xf-tray-sync".into()).spawn(move || {
    std::thread::sleep(Duration::from_millis(250));
    PENDING.store(false, Ordering::SeqCst);
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
      let arc = app2.state::<Shared>().0.clone();
      let st = arc.lock().unwrap();
      sync_tray(&app2, &st);
    });
  });
}

/// 托盘图标与完整菜单延迟到主窗口首帧之后在主线程构建（惰性加载界面，不占启动关键路径）。
fn create_tray(app: &AppHandle) {
  if app.tray_by_id("tray").is_some() {
    return;
  }
  let menu = {
    let arc = app.state::<Shared>().0.clone();
    let st = arc.lock().unwrap();
    build_menu(app, &st)
  };
  let Ok(menu) = menu else { return };
  let Ok(icon) = tauri::image::Image::from_bytes(TRAY_PNG) else { return };
  let tray = TrayIconBuilder::with_id("tray")
    .icon(icon)
    .tooltip("小梵桌宠 · 小梵剧场　右键菜单")
    .menu(&menu)
    .on_tray_icon_event(|tray, ev| {
      if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
        let app = tray.app_handle();
        let arc = app.state::<Shared>().0.clone();
        let mut st = arc.lock().unwrap();
        recall(app, &mut st);
      }
    })
    .build(app);
  if let Err(e) = tray {
    eprintln!("托盘创建失败（没有 StatusNotifier 宿主时可忽略）: {e}");
  }
}

fn recall(app: &AppHandle, st: &mut Roam) {
  if st.fallback {
    if let Some(w) = app.get_webview_window("main") {
      let _ = w.show();
      let _ = w.set_focus();
    }
    return;
  }
  let a = st.area;
  st.at = Some((a.0 + a.2 / 2.0, a.1 + a.3));
  configure(app, st, false);
  if let Some(w) = app.get_webview_window("main") {
    let _ = w.show();
  }
}

fn configure(app: &AppHandle, st: &mut Roam, arrive: bool) {
  if let Ok(Some(m)) = app.primary_monitor() {
    let sf = m.scale_factor();
    let wa = m.work_area();
    st.area = (
      wa.position.x as f64 / sf,
      wa.position.y as f64 / sf,
      wa.size.width as f64 / sf,
      wa.size.height as f64 / sf,
    );
  }
  let a = st.area;
  st.w = st.w.min(a.2).min(a.3);
  if st.at.is_none() {
    st.at = Some((a.0 + a.2 * if st.selftest { 0.38 } else { 0.29 }, a.1 + a.3));
  }
  let (ax, ay) = st.at.unwrap();
  st.at = Some(bound(ax, ay, a, st.w));
  place_at_anchor(app, st);
  let (ax, ay) = st.at.unwrap();
  emit(
    app,
    "config",
    json!({
      "area": { "x": a.0, "y": a.1, "width": a.2, "height": a.3 },
      "w": st.w,
      "at": { "x": ax, "y": ay },
      "arrive": arrive,
      "settings": { "mode": st.mode, "react": st.react && !st.selftest, "volume": st.volume, "dialogues": st.dialogues }
    }),
  );
  queue_tray_sync(app);
}

/// 壳页面与媒体统一由本机回环 HTTP 提供：WebKitGTK 的媒体管线只认 http(s)/file（不支持自定义协议 / Blob URL），
/// 页面与视频同源后 <video> 直接可播，CSP 的 'self' 也按 http://127.0.0.1:<port> 正常匹配。
static SHELL_PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();

fn page(name: &str) -> WebviewUrl {
  match SHELL_PORT.get() {
    Some(port) => match format!("http://127.0.0.1:{port}/{name}").parse() {
      Ok(u) => WebviewUrl::External(u),
      Err(_) => WebviewUrl::App(name.into()),
    },
    None => WebviewUrl::App(name.into()),
  }
}

/// 资源来源：XFPK 归档（发布形态，默认）或散文件目录（开发 / XIAOFANIX_ROOT 指向目录时）。
#[derive(Clone)]
enum Source {
  Dir(PathBuf),
  Pack(Arc<Store>),
}

fn start_shell_server(source: Option<Source>) -> u16 {
  let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind shell server");
  let port = listener.local_addr().expect("shell server addr").port();
  std::thread::spawn(move || {
    for stream in listener.incoming() {
      let Ok(stream) = stream else { continue };
      let source = source.clone();
      std::thread::spawn(move || {
        let _ = handle_shell_conn(stream, source);
      });
    }
  });
  port
}

fn handle_shell_conn(mut stream: TcpStream, source: Option<Source>) -> std::io::Result<()> {
  let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
  let _ = stream.set_write_timeout(Some(Duration::from_secs(20)));
  let mut buf = Vec::with_capacity(2048);
  let mut tmp = [0u8; 1024];
  while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16384 {
    let n = stream.read(&mut tmp)?;
    if n == 0 {
      break;
    }
    buf.extend_from_slice(&tmp[..n]);
  }
  let head = String::from_utf8_lossy(&buf).into_owned();
  let mut lines = head.split("\r\n");
  let first = lines.next().unwrap_or("");
  let mut parts = first.split_whitespace();
  let method = parts.next().unwrap_or("").to_string();
  let target = parts.next().unwrap_or("/").to_string();
  let path = target.split('?').next().unwrap_or("/").to_string();
  let debug = std::env::var_os("XIAOFANIX_DEBUG").is_some();
  let resp = if method != "GET" && method != "HEAD" {
    http::Response::builder().status(405).body(Vec::new()).unwrap()
  } else {
    let mut rb = http::Request::builder().method("GET").uri(path.as_str());
    for line in lines {
      if let Some((k, v)) = line.split_once(':') {
        if k.eq_ignore_ascii_case("range") {
          rb = rb.header(http::header::RANGE, v.trim());
        }
      }
    }
    let req = rb.body(Vec::new()).unwrap();
    match &source {
      Some(Source::Dir(r)) => serve_file(r, &req),
      Some(Source::Pack(store)) => serve_pack(store, &req),
      None => http::Response::builder()
        .status(404)
        .header(http::header::CONTENT_TYPE, "text/plain")
        .body(b"no resource source".to_vec())
        .unwrap(),
    }
  };
  if debug {
    eprintln!("[http] {method} {path} -> {}", resp.status());
  }
  let mut out = Vec::with_capacity(256);
  {
    let _ = write!(out, "HTTP/1.1 {} {}\r\n", resp.status().as_u16(), resp.status().canonical_reason().unwrap_or("OK"));
    for (k, v) in resp.headers() {
      let _ = write!(out, "{}: {}\r\n", k.as_str(), v.to_str().unwrap_or(""));
    }
  }
  out.extend_from_slice(b"Connection: close\r\n\r\n");
  stream.write_all(&out)?;
  if method != "HEAD" {
    stream.write_all(resp.body())?;
  }
  stream.flush()
}

fn invite(app: &AppHandle, st: &mut Roam) {
  if st.panel || st.invitation || st.area.2 <= 0.0 {
    return;
  }
  let a = st.area;
  let width = 1170f64.min((a.2 * 0.96).round()).min((a.3 * 1.34).round());
  let height = (width / 1.44).ceil();
  let x = (a.0 + (a.2 - width) / 2.0).round();
  let y = (a.1 + (a.3 - height) / 2.0).round();
  st.answer = "cancel".into();
  st.invitation = true;
  emit(app, "choose", Value::Null);
  let built = WebviewWindowBuilder::new(app, "invite", page("invite.html"))
    .title("小梵 · 爱心邀请")
    .inner_size(width, height)
    .position(x, y)
    .decorations(false)
    .transparent(true)
    .resizable(false)
    .skip_taskbar(true)
    .always_on_top(true)
    .shadow(false)
    .focused(!st.selftest)
    .visible(!st.selftest)
    .initialization_script(INVITE_SHIM)
    .build();
  if let Err(e) = built {
    eprintln!("无法打开爱心邀请窗口: {e}");
    st.invitation = false;
    emit(app, "resume", Value::Null);
  }
}

/// 惰性加载界面：设置窗口只在第一次点托盘「设置…」时创建，页面 settings.html/settings.js
/// 也在那一刻才从 XFPK 归档按需解压；之后再点只把已有窗口提到前面。
fn open_settings(app: &AppHandle) {
  if let Some(w) = app.get_webview_window("settings") {
    let _ = w.show();
    let _ = w.unminimize();
    let _ = w.set_focus();
    return;
  }
  let built = WebviewWindowBuilder::new(app, "settings", page("settings.html"))
    .title("小梵桌宠 · 设置")
    .inner_size(420.0, 700.0)
    .min_inner_size(380.0, 560.0)
    .resizable(false)
    .center()
    .build();
  if let Err(e) = built {
    eprintln!("无法打开设置窗口: {e}");
  }
}

fn select(app: &AppHandle, st: &mut Roam) {
  if st.panel || st.invitation {
    return;
  }
  let a = st.area;
  st.panel = true;
  st.panel_gen += 1;
  let gen = st.panel_gen;
  emit(app, "choose", Value::Null);
  let built = WebviewWindowBuilder::new(app, "choose", page("choose.html"))
    .title("选个落脚点")
    .inner_size(a.2, a.3)
    .position(a.0, a.1)
    .decorations(false)
    .transparent(true)
    .resizable(false)
    .skip_taskbar(true)
    .always_on_top(true)
    .shadow(false)
    .focused(!st.selftest)
    .visible(!st.selftest)
    .initialization_script(CHOOSE_SHIM)
    .build();
  if let Err(e) = built {
    eprintln!("无法打开选落脚点窗口: {e}");
    st.panel = false;
    emit(app, "resume", Value::Null);
    return;
  }
  // 15 秒不选自动取消
  let app2 = app.clone();
  std::thread::spawn(move || {
    std::thread::sleep(Duration::from_secs(15));
    let arc = app2.state::<Shared>().0.clone();
    let stale = {
      let s = arc.lock().unwrap();
      s.panel && s.panel_gen == gen
    };
    if stale {
      if let Some(w) = app2.get_webview_window("choose") {
        let _ = w.close();
      }
    }
  });
}

fn quit(app: &AppHandle) {
  let arc = app.state::<Shared>().0.clone();
  {
    let mut st = arc.lock().unwrap();
    if !st.fallback && st.label != "落地问候" {
      remember(app, &st);
    }
    st.config.flush();
    st.ready = false;
    st.panel = false;
    st.invitation = false;
  }
  for label in ["invite", "choose", "settings"] {
    if let Some(w) = app.get_webview_window(label) {
      let _ = w.destroy();
    }
  }
  app.exit(0);
}

// ───────────────────────────── 菜单 ─────────────────────────────

fn gesture_items() -> Vec<(String, String)> {
  let v: Value = serde_json::from_str(GESTURES).unwrap_or(Value::Null);
  let mut out = Vec::new();
  if let Some(map) = v.as_object() {
    for (key, item) in map {
      if item.get("album").and_then(|b| b.as_bool()) == Some(true) {
        out.push((key.clone(), item.get("label").and_then(|l| l.as_str()).unwrap_or(key).to_string()));
      }
    }
  }
  out
}

fn build_menu(app: &AppHandle, st: &Roam) -> tauri::Result<Menu<Wry>> {
  let item = |id: &str, text: &str| MenuItem::with_id(app, id, text, true, None::<&str>);
  let sep = || PredefinedMenuItem::separator(app);

  let mut top: Vec<Box<dyn tauri::menu::IsMenuItem<Wry>>> = Vec::new();
  top.push(Box::new(item("act:look", if st.napping() { "轻声叫醒" } else { "叫小梵 · 歪头回应" })?));
  top.push(Box::new(item("act:toast", "和小梵碰杯")?));

  // 小梵剧场（album 动作）
  {
    let entries = gesture_items();
    let mut subs: Vec<Box<dyn tauri::menu::IsMenuItem<Wry>>> = Vec::new();
    for (key, label) in entries {
      subs.push(Box::new(item(&format!("act:{key}"), &label)?));
    }
    let refs: Vec<&dyn tauri::menu::IsMenuItem<Wry>> = subs.iter().map(|b| b.as_ref()).collect();
    top.push(Box::new(Submenu::with_items(app, "小梵剧场", true, &refs)?));
  }
  top.push(Box::new(item("invite", "爱心邀请")?));

  // 打盹与睡觉
  {
    let wake = MenuItem::with_id(app, "act:wake", "轻声叫醒", st.napping(), None::<&str>)?;
    let auto = CheckMenuItem::with_id(app, "toggle:autoSleep", "电脑空闲 3 分钟后入睡", true, st.auto_sleep, None::<&str>)?;
    let sub = Submenu::with_items(
      app,
      "打盹与睡觉",
      true,
      &[&item("act:yawn", "只打个哈欠")?, &item("act:nap", "打个盹 · 过一会儿醒")?, &item("act:sleep", "让小梵睡觉")?, &wake, &sep()?, &auto],
    )?;
    top.push(Box::new(sub));
  }
  // 更多动作
  {
    let sub = Submenu::with_items(
      app,
      "更多动作",
      true,
      &[
        &item("act:entry", "再来一次登场")?,
        &item("act:lift", "提起演示 · 也可按住拖动")?,
        &item("act:tipsy", "我才没醉")?,
        &item("act:heart", "送你一颗心")?,
        &item("act:call", "撒娇招呼")?,
        &item("act:smile", "夸夸她")?,
        &item("act:poke", "戳戳脸颊")?,
        &item("act:shush", "嘘，替我保密")?,
        &item("act:jealous", "吃醋了")?,
        &item("act:point", "看那边 · 点指尖选落脚点")?,
        &item("act:bye", "明天见 · 挥手鞠躬")?,
        &sep()?,
        &item("act:tour", "斜向连续改道")?,
        &item("act:demo", "左右往返 · 连续步行")?,
        &item("act:turn", "可灵漫步 · 完整动作")?,
      ],
    )?;
    top.push(Box::new(sub));
  }
  top.push(Box::new(CheckMenuItem::with_id(app, "toggle:dialogues", "显示对话气泡", true, st.dialogues, None::<&str>)?));
  top.push(Box::new(CheckMenuItem::with_id(app, "toggle:react", "主动回应鼠标停留", true, st.react, None::<&str>)?));
  top.push(Box::new(sep()?));
  {
    let turn = MenuItem::with_id(app, "turnNow", "现在回头", st.can_turn(), None::<&str>)?;
    top.push(Box::new(turn));
  }
  top.push(Box::new(item("act:sip", "喝一口")?));
  top.push(Box::new(item("act:pat", "摸摸头")?));
  top.push(Box::new(sep()?));
  top.push(Box::new(CheckMenuItem::with_id(app, "toggle:intro", "启动时播放爱心邀请", true, st.intro, None::<&str>)?));
  top.push(Box::new(item("select", "选个落脚点…   Shift + 单击")?));
  top.push(Box::new(item("home", "走回任务栏")?));
  top.push(Box::new(CheckMenuItem::with_id(app, "mode:rail", "沿任务栏散步", true, st.mode == "rail", None::<&str>)?));
  top.push(Box::new(CheckMenuItem::with_id(app, "mode:free", "桌面自由散步", true, st.mode == "free", None::<&str>)?));
  top.push(Box::new(CheckMenuItem::with_id(app, "mode:off", "停下散步", true, st.mode == "off", None::<&str>)?));
  top.push(Box::new(sep()?));
  top.push(Box::new(CheckMenuItem::with_id(app, "toggle:onTop", "保持置顶", true, st.on_top, None::<&str>)?));
  {
    let small = CheckMenuItem::with_id(app, "size:192", "小号", true, (st.w - 192.0).abs() < 0.5, None::<&str>)?;
    let normal = CheckMenuItem::with_id(app, "size:254", "标准", true, (st.w - 254.0).abs() < 0.5, None::<&str>)?;
    let big = CheckMenuItem::with_id(app, "size:344", "大号", true, (st.w - 344.0).abs() < 0.5, None::<&str>)?;
    let sub = Submenu::with_items(app, "大小", true, &[&small, &normal, &big])?;
    top.push(Box::new(sub));
  }
  top.push(Box::new(item("recall", "回到主屏中央")?));
  top.push(Box::new(item("settings", "设置…")?));
  top.push(Box::new(item("quit", "退出小梵")?));

  let refs: Vec<&dyn tauri::menu::IsMenuItem<Wry>> = top.iter().map(|b| b.as_ref()).collect();
  Menu::with_items(app, &refs)
}

fn fallback_menu(app: &AppHandle) -> tauri::Result<Menu<Wry>> {
  let title = MenuItem::with_id(app, "noop", "小梵桌宠 · 应用内模式（Wayland）", false, None::<&str>)?;
  let show = MenuItem::with_id(app, "recall", "显示窗口", true, None::<&str>)?;
  let settings = MenuItem::with_id(app, "settings", "设置…", true, None::<&str>)?;
  let quit_item = MenuItem::with_id(app, "quit", "退出小梵", true, None::<&str>)?;
  Menu::with_items(app, &[&title, &show, &settings, &PredefinedMenuItem::separator(app)?, &quit_item])
}

fn on_menu(app: &AppHandle, id: &str) {
  let arc = app.state::<Shared>().0.clone();
  match id {
    "noop" => return,
    "quit" => return quit(app),
    "recall" => {
      let mut st = arc.lock().unwrap();
      return recall(app, &mut st);
    }
    "invite" => {
      let mut st = arc.lock().unwrap();
      return invite(app, &mut st);
    }
    "select" => {
      let mut st = arc.lock().unwrap();
      return select(app, &mut st);
    }
    "settings" => return open_settings(app),
    "home" => return emit(app, "home", Value::Null),
    "turnNow" => return emit(app, "turnNow", Value::Null),
    _ => {}
  }
  let mut st = arc.lock().unwrap();
  if let Some(key) = id.strip_prefix("act:") {
    emit(app, "act", json!(key));
  } else if let Some(key) = id.strip_prefix("mode:") {
    if ["rail", "free", "off"].contains(&key) {
      st.mode = key.to_string();
      emit(app, "mode", json!(key));
      remember(app, &st);
    }
  } else if let Some(n) = id.strip_prefix("size:") {
    if let Ok(n) = n.parse::<f64>() {
      if [192.0, 254.0, 344.0].contains(&n) {
        st.w = n;
        configure(app, &mut st, false);
      }
    }
  } else if let Some(key) = id.strip_prefix("toggle:") {
    match key {
      "autoSleep" => {
        st.auto_sleep = !st.auto_sleep;
        if !st.auto_sleep {
          emit(app, "idleTime", json!(0));
        }
      }
      "dialogues" => {
        st.dialogues = !st.dialogues;
        emit(app, "dialogues", json!(st.dialogues));
        if !st.dialogues && st.label == "待机" {
          emit(app, "act", json!("shush"));
        }
      }
      "react" => {
        st.react = !st.react;
        emit(app, "react", json!(st.react));
      }
      "intro" => st.intro = !st.intro,
      "onTop" => {
        st.on_top = !st.on_top;
        if let Some(w) = app.get_webview_window("main") {
          let _ = w.set_always_on_top(st.on_top);
        }
      }
      _ => {}
    }
    remember(app, &st);
  }
  drop(st);
  queue_tray_sync(app);
}

// ───────────────────────────── 命令 ─────────────────────────────

#[tauri::command]
async fn roam_config_get(app: AppHandle, win: WebviewWindow) -> Result<Config, String> {
  if win.label() != "settings" {
    return Err("仅设置窗口可读取配置".into());
  }
  let arc = app.state::<Shared>().0.clone();
  let st = arc.lock().unwrap();
  Ok(snapshot(&st))
}

#[tauri::command]
async fn roam_config_set(app: AppHandle, win: WebviewWindow, patch: Value) -> Result<Config, String> {
  if win.label() != "settings" {
    return Err("仅设置窗口可修改配置".into());
  }
  let arc = app.state::<Shared>().0.clone();
  let mut st = arc.lock().unwrap();
  let mut resized = false;
  if let Some(v) = patch.get("dialogues").and_then(|v| v.as_bool()) {
    if st.dialogues != v {
      st.dialogues = v;
      emit(&app, "dialogues", json!(st.dialogues));
      if !st.dialogues && st.label == "待机" {
        emit(&app, "act", json!("shush"));
      }
    }
  }
  if let Some(v) = patch.get("react").and_then(|v| v.as_bool()) {
    if st.react != v {
      st.react = v;
      emit(&app, "react", json!(st.react));
    }
  }
  if let Some(v) = patch.get("autoSleep").and_then(|v| v.as_bool()) {
    if st.auto_sleep != v {
      st.auto_sleep = v;
      if !st.auto_sleep {
        emit(&app, "idleTime", json!(0));
      }
    }
  }
  if let Some(v) = patch.get("intro").and_then(|v| v.as_bool()) {
    st.intro = v;
  }
  if let Some(v) = patch.get("onTop").and_then(|v| v.as_bool()) {
    if st.on_top != v {
      st.on_top = v;
      if let Some(w) = app.get_webview_window("main") {
        let _ = w.set_always_on_top(st.on_top);
      }
    }
  }
  if let Some(v) = patch.get("mode").and_then(|v| v.as_str()) {
    if !["off", "free", "rail"].contains(&v) {
      return Err("非法的散步模式".into());
    }
    if st.mode != v {
      st.mode = v.to_string();
      emit(&app, "mode", json!(v));
    }
  }
  if let Some(v) = patch.get("volume").and_then(|v| v.as_i64()) {
    if ![0, 35, 65, 100].contains(&v) {
      return Err("非法的音量".into());
    }
    st.volume = v;
  }
  if let Some(v) = patch.get("w").and_then(|v| v.as_f64()) {
    if ![192.0, 254.0, 344.0].iter().any(|s| (*s - v).abs() < 0.5) {
      return Err("非法的窗口宽度".into());
    }
    if (st.w - v).abs() >= 0.5 {
      st.w = v;
      resized = true;
    }
  }
  if resized {
    configure(&app, &mut st, false);
  }
  remember(&app, &st);
  Ok(snapshot(&st))
}

#[tauri::command]
async fn roam_debug(msg: String) {
  if std::env::var_os("XIAOFANIX_DEBUG").is_some() {
    eprintln!("[renderer] {msg}");
  }
}

#[tauri::command]
async fn roam_init(app: AppHandle, win: WebviewWindow) {
  if std::env::var_os("XIAOFANIX_DEBUG").is_some() { eprintln!("[cmd] roam_init"); }
  if win.label() != "main" {
    return;
  }
  let arc = app.state::<Shared>().0.clone();
  let mut st = arc.lock().unwrap();
  if st.fallback {
    return;
  }
  let arrive = !st.intro;
  configure(&app, &mut st, arrive);
}

#[tauri::command]
async fn roam_ready(app: AppHandle, win: WebviewWindow) {
  if std::env::var_os("XIAOFANIX_DEBUG").is_some() { eprintln!("[cmd] roam_ready"); }
  if win.label() != "main" {
    return;
  }
  let arc = app.state::<Shared>().0.clone();
  let mut st = arc.lock().unwrap();
  st.ready = true;
  if st.intro && !st.fallback && !st.invitation && !st.selftest {
    invite(&app, &mut st);
  }
}

#[tauri::command]
async fn roam_status(app: AppHandle, win: WebviewWindow, s: String) {
  if std::env::var_os("XIAOFANIX_DEBUG").is_some() { eprintln!("[cmd] roam_status"); }
  if win.label() != "main" {
    return;
  }
  let arc = app.state::<Shared>().0.clone();
  let mut st = arc.lock().unwrap();
  let was = st.napping();
  st.label = s.clone();
  if st.selftest {
    println!("{s}");
    if s.contains("失败") {
      eprintln!("渲染端报告失败: {s}");
      std::process::exit(1);
    }
  } else if s == "待机" {
    remember(&app, &st);
  }
  let changed = was != st.napping();
  drop(st);
  if changed {
    queue_tray_sync(&app);
  }
}

#[tauri::command]
async fn roam_place(app: AppHandle, win: WebviewWindow, x: f64, y: f64) {
  if std::env::var_os("XIAOFANIX_DEBUG").is_some() { eprintln!("[cmd] roam_place"); }
  if win.label() != "main" || !x.is_finite() || !y.is_finite() {
    return;
  }
  let arc = app.state::<Shared>().0.clone();
  let mut st = arc.lock().unwrap();
  if st.fallback {
    return;
  }
  let (ax, ay) = bound(x, y, st.area, st.w);
  st.at = Some((ax, ay));
  place_at_anchor(&app, &st);
}

#[tauri::command]
async fn roam_hit(app: AppHandle, win: WebviewWindow, v: bool) {
  if std::env::var_os("XIAOFANIX_DEBUG").is_some() { eprintln!("[cmd] roam_hit"); }
  if win.label() != "main" {
    return;
  }
  app.state::<Shared>().0.lock().unwrap().can_hit = v;
  if let Some(w) = app.get_webview_window("main") {
    let _ = w.set_ignore_cursor_events(!v);
  }
}

#[tauri::command]
async fn roam_pick(app: AppHandle, win: WebviewWindow) {
  if std::env::var_os("XIAOFANIX_DEBUG").is_some() { eprintln!("[cmd] roam_pick"); }
  if win.label() != "main" {
    return;
  }
  let arc = app.state::<Shared>().0.clone();
  let mut st = arc.lock().unwrap();
  select(&app, &mut st);
}

#[tauri::command]
async fn roam_invite(app: AppHandle, win: WebviewWindow) {
  if std::env::var_os("XIAOFANIX_DEBUG").is_some() { eprintln!("[cmd] roam_invite"); }
  if win.label() != "main" {
    return;
  }
  let arc = app.state::<Shared>().0.clone();
  let mut st = arc.lock().unwrap();
  invite(&app, &mut st);
}

#[tauri::command]
async fn roam_menu(app: AppHandle, win: WebviewWindow) {
  if std::env::var_os("XIAOFANIX_DEBUG").is_some() { eprintln!("[cmd] roam_menu"); }
  if win.label() != "main" {
    return;
  }
  let menu = {
    let arc = app.state::<Shared>().0.clone();
    let st = arc.lock().unwrap();
    match build_menu(&app, &st) {
      Ok(m) => m,
      Err(_) => return,
    }
  };
  if let Some(w) = app.get_webview_window("main") {
    let webview: &tauri::Webview<Wry> = w.as_ref();
    let _ = menu.popup(webview.window());
  }
}

#[tauri::command]
async fn roam_answer(app: AppHandle, win: WebviewWindow, value: String) {
  if std::env::var_os("XIAOFANIX_DEBUG").is_some() { eprintln!("[cmd] roam_answer"); }
  if win.label() != "invite" || !["yes", "no", "hesitated", "cancel"].contains(&value.as_str()) {
    return;
  }
  app.state::<Shared>().0.lock().unwrap().answer = value;
  if let Some(w) = app.get_webview_window("invite") {
    let _ = w.close();
  }
}

#[tauri::command]
async fn roam_picked(
  app: AppHandle,
  win: WebviewWindow,
  x: Option<f64>,
  y: Option<f64>,
) {
  if std::env::var_os("XIAOFANIX_DEBUG").is_some() { eprintln!("[cmd] roam_picked"); }
  if win.label() != "choose" || !app.state::<Shared>().0.lock().unwrap().panel {
    return;
  }
  if let (Some(px), Some(py)) = (x, y) {
    if let Some(panel) = app.get_webview_window("choose") {
      if let Ok(pos) = panel.outer_position() {
        let sf = panel.scale_factor().unwrap_or(1.0);
        let (bx, by) = (pos.x as f64 / sf, pos.y as f64 / sf);
        emit(&app, "go", json!({ "x": px + bx, "y": py + by }));
      }
    }
  }
  if let Some(panel) = app.get_webview_window("choose") {
    let _ = panel.close();
  }
}

// ───────────────────────────── 资源协议 xiaofan:// ─────────────────────────────

fn mime_for(path: &str) -> &'static str {
  match path.rsplit('.').next().unwrap_or("") {
    "html" => "text/html; charset=utf-8",
    "js" => "text/javascript; charset=utf-8",
    "css" => "text/css; charset=utf-8",
    "json" => "application/json",
    "png" => "image/png",
    "webp" => "image/webp",
    "webm" => "video/webm",
    "svg" => "image/svg+xml",
    _ => "application/octet-stream",
  }
}

fn percent_decode(s: &str) -> String {
  let b = s.as_bytes();
  let mut out = Vec::with_capacity(b.len());
  let mut i = 0;
  while i < b.len() {
    if b[i] == b'%' && i + 2 < b.len() {
      if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
        out.push(v);
        i += 3;
        continue;
      }
    }
    out.push(b[i]);
    i += 1;
  }
  String::from_utf8_lossy(&out).into_owned()
}

/// 从资源目录（安装包里的 /usr/lib/xiaofanix，或开发时的 .build/release）读文件；
/// 支持单段 Range（WebKit 对 <video> 会发 Range 请求）。
fn serve_file(root: &Path, req: &http::Request<Vec<u8>>) -> http::Response<Vec<u8>> {
  let bad = |code: u16, msg: &str| {
    http::Response::builder()
      .status(code)
      .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
      .body(msg.as_bytes().to_vec())
      .unwrap()
  };
  let rel = percent_decode(req.uri().path().trim_start_matches('/'));
  if rel.is_empty() || rel.starts_with('/') || rel.split('/').any(|c| c == ".." || c == "\\") {
    return bad(403, "forbidden");
  }
  let path = root.join(&rel);
  let Ok(mut f) = fs::File::open(&path) else {
    return bad(404, "not found");
  };
  let Ok(meta) = f.metadata() else {
    return bad(500, "stat failed");
  };
  let len = meta.len();
  let mime = mime_for(&rel);
  if let Some(range) = req.headers().get(http::header::RANGE).and_then(|v| v.to_str().ok()) {
    if let Some(spec) = range.strip_prefix("bytes=") {
      let first = spec.split(',').next().unwrap_or("");
      let (s, e) = first.split_once('-').unwrap_or(("", ""));
      let parse = |t: &str| t.parse::<u64>().ok();
      let rng = match (parse(s), parse(e)) {
        (Some(start), Some(end)) => Some((start, end.min(len.saturating_sub(1)))),
        (Some(start), None) => Some((start, len.saturating_sub(1))),
        (None, Some(suffix)) => Some((len.saturating_sub(suffix), len.saturating_sub(1))),
        _ => None,
      };
      if let Some((start, end)) = rng {
        if start <= end && start < len {
          let n = end - start + 1;
          let mut buf = vec![0u8; n as usize];
          if f.seek(SeekFrom::Start(start)).is_ok() && f.read_exact(&mut buf).is_ok() {
            return http::Response::builder()
              .status(206)
              .header(http::header::CONTENT_TYPE, mime)
              .header(http::header::ACCEPT_RANGES, "bytes")
              .header(http::header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
              .header(http::header::CONTENT_LENGTH, n.to_string())
              .header(http::header::CACHE_CONTROL, "no-store")
              .body(buf)
              .unwrap();
          }
        }
      }
      return http::Response::builder()
        .status(416)
        .header(http::header::CONTENT_RANGE, format!("bytes */{len}"))
        .body(Vec::new())
        .unwrap();
    }
  }
  let mut buf = Vec::with_capacity(len as usize);
  if f.read_to_end(&mut buf).is_err() {
    return bad(500, "read failed");
  }
  http::Response::builder()
    .status(200)
    .header(http::header::CONTENT_TYPE, mime)
    .header(http::header::ACCEPT_RANGES, "bytes")
    .header(http::header::CONTENT_LENGTH, buf.len().to_string())
    .header(http::header::CACHE_CONTROL, "no-store")
    .body(buf)
    .unwrap()
}

/// 从 XFPK 归档按需读取单个素材：解压交给线程池并行执行，结果进入 LRU 缓存；
/// 之后的 Range 请求直接命中缓存切片（`<video>` 播放时会连续发多个 Range）。
fn serve_pack(store: &Store, req: &http::Request<Vec<u8>>) -> http::Response<Vec<u8>> {
  let bad = |code: u16, msg: &str| {
    http::Response::builder()
      .status(code)
      .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
      .body(msg.as_bytes().to_vec())
      .unwrap()
  };
  let rel = percent_decode(req.uri().path().trim_start_matches('/'));
  if rel.is_empty() || rel.starts_with('/') || rel.split('/').any(|c| c == ".." || c == "\\") {
    return bad(403, "forbidden");
  }
  let t0 = Instant::now();
  let data = match store.get(&rel) {
    Ok(d) => d,
    Err(e) if e == "not found" => return bad(404, "not found"),
    Err(e) => {
      eprintln!("xfpk 解压失败 {rel}: {e}");
      return bad(500, "decode failed");
    }
  };
  let mime = mime_for(&rel);
  let len = data.len() as u64;
  let debug = std::env::var_os("XIAOFANIX_DEBUG").is_some();
  if let Some(range) = req.headers().get(http::header::RANGE).and_then(|v| v.to_str().ok()) {
    if let Some(spec) = range.strip_prefix("bytes=") {
      let first = spec.split(',').next().unwrap_or("");
      let (s, e) = first.split_once('-').unwrap_or(("", ""));
      let parse = |t: &str| t.parse::<u64>().ok();
      let rng = match (parse(s), parse(e)) {
        (Some(start), Some(end)) => Some((start, end.min(len.saturating_sub(1)))),
        (Some(start), None) => Some((start, len.saturating_sub(1))),
        (None, Some(suffix)) => Some((len.saturating_sub(suffix), len.saturating_sub(1))),
        _ => None,
      };
      if let Some((start, end)) = rng {
        if start <= end && start < len {
          let body = data[start as usize..=end as usize].to_vec();
          if debug {
            eprintln!("[xfpk] {rel} range {start}-{end}/{len} ({:.1} ms)", t0.elapsed().as_secs_f64() * 1e3);
          }
          return http::Response::builder()
            .status(206)
            .header(http::header::CONTENT_TYPE, mime)
            .header(http::header::ACCEPT_RANGES, "bytes")
            .header(http::header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
            .header(http::header::CONTENT_LENGTH, body.len().to_string())
            .header(http::header::CACHE_CONTROL, "no-store")
            .body(body)
            .unwrap();
        }
      }
      return http::Response::builder()
        .status(416)
        .header(http::header::CONTENT_RANGE, format!("bytes */{len}"))
        .body(Vec::new())
        .unwrap();
    }
  }
  if debug {
    eprintln!("[xfpk] {rel} full {len} ({:.1} ms)", t0.elapsed().as_secs_f64() * 1e3);
  }
  http::Response::builder()
    .status(200)
    .header(http::header::CONTENT_TYPE, mime)
    .header(http::header::ACCEPT_RANGES, "bytes")
    .header(http::header::CONTENT_LENGTH, len.to_string())
    .header(http::header::CACHE_CONTROL, "no-store")
    .body(data.to_vec())
    .unwrap()
}

fn has_assets(dir: &Path) -> bool {
  dir.join("pet.html").is_file() && dir.join("clips").is_dir()
}

/// 尝试把文件当作 XFPK 归档打开：建立索引常驻 + 启动解压线程池 + LRU 缓存。
fn open_pack(path: &Path) -> Option<Source> {
  if !path.is_file() {
    return None;
  }
  match Archive::open(path) {
    Ok(a) => {
      let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(2, 4);
      let cache_mb: usize = std::env::var("XIAOFANIX_CACHE_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(64);
      let store = Store::new(a, workers, cache_mb.saturating_mul(1024 * 1024));
      if std::env::var_os("XIAOFANIX_DEBUG").is_some() {
        eprintln!(
          "[xfpk] opened {} — {} files, archive {:.2} MiB, index {} B, workers {}, cache {} MiB",
          path.display(),
          store.archive().entry_count(),
          (store.archive().comp_total + store.archive().index_len + 32) as f64 / 1048576.0,
          store.archive().index_len,
          store.workers,
          cache_mb
        );
      }
      Some(Source::Pack(Arc::new(store)))
    }
    Err(e) => {
      eprintln!("无法打开资源归档 {}: {e}", path.display());
      None
    }
  }
}

/// 找资源来源：XIAOFANIX_ROOT（归档文件或目录）→ 安装资源目录的 xiaofanix.xfpk → 可执行文件旁 →
/// 开发目录 → 回退旧的散文件目录（pet.html + clips/）。
fn resolve_source(app: &AppHandle) -> Option<Source> {
  if let Some(p) = std::env::var_os("XIAOFANIX_ROOT") {
    let p = PathBuf::from(p);
    if let Some(s) = open_pack(&p) {
      return Some(s);
    }
    if has_assets(&p) {
      return Some(Source::Dir(p));
    }
    if let Some(s) = open_pack(&p.join("xiaofanix.xfpk")) {
      return Some(s);
    }
  }
  let mut packs: Vec<PathBuf> = Vec::new();
  if let Ok(dir) = app.path().resource_dir() {
    packs.push(dir.join("xiaofanix.xfpk"));
    packs.push(dir.join("resources/xiaofanix.xfpk"));
  }
  if let Ok(exe) = std::env::current_exe() {
    if let Some(dir) = exe.parent() {
      packs.push(dir.join("xiaofanix.xfpk"));
      for sub in ["../lib/xiaofanix", "../lib/XiaoFanix", "../share/xiaofanix", "../share/XiaoFanix", "../Resources"] {
        packs.push(dir.join(sub).join("xiaofanix.xfpk"));
      }
    }
  }
  if let Ok(cwd) = std::env::current_dir() {
    packs.push(cwd.join(".build/xiaofanix.xfpk"));
    packs.push(cwd.join("../../.build/xiaofanix.xfpk"));
  }
  for p in &packs {
    if let Some(s) = open_pack(p) {
      return Some(s);
    }
  }
  // 回退：散文件目录（旧布局 / 开发）
  let mut dirs: Vec<PathBuf> = Vec::new();
  if let Ok(dir) = app.path().resource_dir() {
    dirs.push(dir.clone());
    dirs.push(dir.join("resources"));
  }
  if let Ok(exe) = std::env::current_exe() {
    if let Some(dir) = exe.parent() {
      dirs.push(dir.to_path_buf());
      dirs.push(dir.join("../lib/xiaofanix"));
      dirs.push(dir.join("../lib/XiaoFanix"));
      dirs.push(dir.join("../share/xiaofanix"));
      dirs.push(dir.join("../share/XiaoFanix"));
    }
  }
  if let Ok(cwd) = std::env::current_dir() {
    dirs.push(cwd.join(".build/release"));
    dirs.push(cwd.join("../../.build/release"));
  }
  dirs.into_iter().find(|p| has_assets(p)).map(Source::Dir)
}

// ───────────────────────────── 空闲时间（X11 ScreenSaver 扩展） ─────────────────────────────

#[cfg(target_os = "linux")]
fn idle_seconds() -> Option<u64> {
  use x11rb::connection::Connection;
  use x11rb::protocol::screensaver::ConnectionExt as _;
  let (conn, screen_num) = x11rb::connect(None).ok()?;
  let root = conn.setup().roots.get(screen_num)?.root;
  let reply = conn.screensaver_query_info(root).ok()?.reply().ok()?;
  Some((reply.ms_since_user_input / 1000) as u64)
}

#[cfg(not(target_os = "linux"))]
fn idle_seconds() -> Option<u64> {
  None
}

// ───────────────────────────── 自测（--roam-check，精简自测） ─────────────────────────────

fn wait_label(arc: &Arc<Mutex<Roam>>, want: &dyn Fn(&str) -> bool, ms: u64) -> Result<(), String> {
  let t0 = Instant::now();
  while t0.elapsed() < Duration::from_millis(ms) {
    if want(&arc.lock().unwrap().label) {
      return Ok(());
    }
    std::thread::sleep(Duration::from_millis(50));
  }
  Err(format!("Expected motion not observed; label = {:?}", arc.lock().unwrap().label))
}

fn run_selftest(app: AppHandle, arc: Arc<Mutex<Roam>>, finished: Arc<AtomicBool>) -> Result<(), String> {
  let sleep = |ms: u64| std::thread::sleep(Duration::from_millis(ms));
  wait_label(&arc, &|l| l == "落地问候", 8000)?;
  println!("ENTRY PASS");
  wait_label(&arc, &|l| l == "待机", 14000)?;

  // 托盘菜单动作：歪头回应
  emit(&app, "act", json!("look"));
  wait_label(&arc, &|l| l == "歪头回应", 2500)?;
  println!("LOOK PASS");
  wait_label(&arc, &|l| l == "待机", 5400)?;

  // 左右往返 + 中途回头
  let w = arc.lock().unwrap().w;
  emit(&app, "act", json!("demo"));
  wait_label(&arc, &|l| l.contains("向右 · 走动"), 4500)?;
  emit(&app, "turnNow", Value::Null);
  wait_label(&arc, &|l| l.contains("向左 · 走动"), 4000)?;
  println!("WALK PASS");
  wait_label(&arc, &|l| l == "待机", 6500)?;

  // 点击穿透判定：窗口内脸部坐标应命中轮廓，透明角应落空
  emit(&app, "hit", json!({ "x": w * 0.5, "y": w * 0.4 }));
  sleep(400);
  if !arc.lock().unwrap().can_hit {
    return Err("Face hit lost".into());
  }
  emit(&app, "hit", json!({ "x": 0.0, "y": 0.0 }));
  sleep(220);
  if arc.lock().unwrap().can_hit {
    return Err("Transparent corner blocked".into());
  }
  println!("HIT PASS");

  // 爱心邀请窗口：打开 → 关闭 → 收到 answer / resume
  {
    let mut st = arc.lock().unwrap();
    invite(&app, &mut st);
  }
  let t0 = Instant::now();
  while app.get_webview_window("invite").is_none() {
    if t0.elapsed() > Duration::from_millis(3000) {
      return Err("Invitation window did not open".into());
    }
    sleep(30);
  }
  sleep(600);
  if let Some(w) = app.get_webview_window("invite") {
    let _ = w.close();
  }
  let t0 = Instant::now();
  while arc.lock().unwrap().invitation {
    if t0.elapsed() > Duration::from_millis(3000) {
      return Err("Invitation window did not close".into());
    }
    sleep(30);
  }
  println!("INVITE PASS");

  // 惰性设置窗口：按需创建，页面在打开时才从 XFPK 归档解压，随后关闭
  open_settings(&app);
  let t0 = Instant::now();
  while app.get_webview_window("settings").is_none() {
    if t0.elapsed() > Duration::from_millis(3000) {
      return Err("Settings window did not open".into());
    }
    sleep(30);
  }
  sleep(1800);
  if let Some(w) = app.get_webview_window("settings") {
    let _ = w.close();
  }
  let t0 = Instant::now();
  while app.get_webview_window("settings").is_some() {
    if t0.elapsed() > Duration::from_millis(2500) {
      return Err("Settings window did not close".into());
    }
    sleep(30);
  }
  println!("SETTINGS PASS");

  finished.store(true, Ordering::SeqCst);
  println!("TAURI ROAM PASS");
  Ok(())
}

// ───────────────────────────── 启动 ─────────────────────────────

fn main() {
  let args: Vec<String> = std::env::args().collect();
  let selftest = args.iter().any(|a| a == "--roam-check");

  // AppImage（未打包媒体框架）：AppRun 钩子把 GStreamer 插件目录/扫描器指到包内不存在的路径，
  // 这里把系统插件目录补进搜索路径，并丢弃指向不存在文件的扫描器变量，让系统 GStreamer 插件可用。
  #[cfg(target_os = "linux")]
  if std::env::var_os("APPDIR").is_some() {
    for key in ["GST_PLUGIN_SCANNER_1_0", "GST_PLUGIN_SCANNER", "GST_PTP_HELPER_1_0", "GST_PTP_HELPER"] {
      if let Some(v) = std::env::var_os(key) {
        if !Path::new(&v).is_file() {
          std::env::remove_var(key);
        }
      }
    }
    let sys: Vec<String> = [
      "/usr/lib/x86_64-linux-gnu/gstreamer-1.0",
      "/usr/lib/aarch64-linux-gnu/gstreamer-1.0",
      "/usr/lib/gstreamer-1.0",
      "/usr/lib64/gstreamer-1.0",
      "/usr/local/lib/gstreamer-1.0",
    ]
    .iter()
    .filter(|d| Path::new(d).is_dir())
    .map(|d| d.to_string())
    .collect();
    for key in ["GST_PLUGIN_SYSTEM_PATH_1_0", "GST_PLUGIN_PATH_1_0", "GST_PLUGIN_SYSTEM_PATH", "GST_PLUGIN_PATH"] {
      let mut all: Vec<String> = Vec::new();
      if let Ok(cur) = std::env::var(key) {
        for p in cur.split(':') {
          if !p.is_empty() && Path::new(p).is_dir() && !all.iter().any(|x| x == p) {
            all.push(p.to_string());
          }
        }
      }
      for d in &sys {
        if !all.iter().any(|x| x == d) {
          all.push(d.clone());
        }
      }
      if !all.is_empty() {
        std::env::set_var(key, all.join(":"));
      }
    }
  }

  // WebKitGTK 2.50 默认的 playbin2 路径下，带 alpha 的 VP9 WebM 经 http 播放会在开头卡住
  // （file:// 正常、非透明 VP9 正常）；切到 GStreamer playbin3 后播放正常，故默认启用。
  #[cfg(target_os = "linux")]
  if std::env::var_os("WEBKIT_GST_USE_PLAYBIN3").is_none() {
    std::env::set_var("WEBKIT_GST_USE_PLAYBIN3", "1");
  }

  // Linux：有 DISPLAY 就强制走 X11（Wayland 会话下即 XWayland），否则退回应用内窗口。
  let mut fallback = false;
  #[cfg(target_os = "linux")]
  {
    let wants_wayland = args.iter().any(|a| a == "--fan-wayland");
    let has_display = std::env::var_os("DISPLAY").is_some();
    if has_display && !wants_wayland {
      std::env::set_var("GDK_BACKEND", "x11");
    } else {
      fallback = true;
    }
  }
  if cfg!(windows) {
    fallback = false;
  }

  let finished = Arc::new(AtomicBool::new(false));
  let finished2 = finished.clone();

  tauri::Builder::default()
    .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
      let arc = app.state::<Shared>().0.clone();
      let mut st = arc.lock().unwrap();
      recall(app, &mut st);
    }))
    .setup(move |app| {
      let handle = app.handle().clone();
      let source = resolve_source(&handle);
      if source.is_none() {
        eprintln!("警告：找不到资源归档 xiaofanix.xfpk 或 clips 目录（可用 XIAOFANIX_ROOT 指定）");
      }
      let _ = SHELL_PORT.set(start_shell_server(source.clone()));
      // 预取：壳页面/脚本/图标与开场视频在解压线程里提前准备好（与 GTK/WebKit 初始化并行），
      // 窗口发出首批 HTTP 请求时直接命中缓存，不占启动关键路径。
      if let Some(Source::Pack(store)) = &source {
        store.prefetch(&[
          "pet.html",
          "player.js",
          "invite.html",
          "invite.js",
          "choose.html",
          "icon.png",
          "clips/30-Entry.webm",
          "clips/idle.webm",
        ]);
      }

      // 配置系统：ConfigStore 惰性读取（首次 get() 才读盘，缺失/损坏字段退回默认并校验归一化），
      // 之后所有改动只更新内存，由后台线程 350 ms 去抖后原子落盘（退出时 flush 兜底）。
      let config = ConfigStore::new(prefs_dir(selftest).join("preferences.json"), !selftest);
      let saved = config.get();

      let roam = Roam {
        selftest,
        fallback,
        w: saved.w,
        volume: saved.volume,
        dialogues: saved.dialogues,
        react: saved.react,
        auto_sleep: saved.auto_sleep,
        intro: saved.intro,
        on_top: saved.on_top,
        mode: saved.mode.clone(),
        label: String::new(),
        at: saved.at.map(|a| (a.x, a.y)),
        area: (0.0, 0.0, 0.0, 0.0),
        can_hit: false,
        ready: false,
        invitation: false,
        panel: false,
        panel_gen: 0,
        answer: "cancel".into(),
        config,
      };
      let arc = Arc::new(Mutex::new(roam));
      app.manage(Shared(arc.clone()));

      if fallback {
        // 纯 Wayland（无 XWayland）：应用内普通窗口，加载同一套离线播放器的预览页
        let win = WebviewWindowBuilder::new(app, "main", page("preview.html"))
          .title("小梵桌宠 · 应用内模式（Wayland）")
          .inner_size(1120.0, 760.0)
          .min_inner_size(640.0, 480.0)
          .resizable(true)
          .initialization_script(ROAM_SHIM)
          .build()?;
        let _ = win.show();
        if let Ok(menu) = fallback_menu(&handle) {
          let _ = TrayIconBuilder::with_id("tray")
            .icon(tauri::image::Image::from_bytes(TRAY_PNG)?)
            .tooltip("小梵桌宠 · 应用内模式（Wayland）")
            .menu(&menu)
            .build(app);
        }
        return Ok(());
      }

      // 主窗口：透明、无边框、置顶、不抢焦点、不上任务栏
      let (x0, y0, w0, h0, on_top) = {
        let st = arc.lock().unwrap();
        let a = st.area;
        let at = st.at.unwrap_or((a.0 + a.2 * if selftest { 0.38 } else { 0.29 }, a.1 + a.3));
        (
          at.0 - st.w / 2.0,
          at.1 - (st.w * GROUND) / STAGE - MARGIN,
          st.w,
          st.w + 2.0 * MARGIN,
          st.on_top,
        )
      };
      let win = WebviewWindowBuilder::new(app, "main", page("pet.html"))
        .title("小梵 · 桌面漫步")
        .inner_size(w0, h0)
        .position(x0.round(), y0.round())
        .decorations(false)
        .transparent(true)
        .resizable(false)
        .skip_taskbar(true)
        .always_on_top(on_top)
        .shadow(false)
        .focused(false)
        .focusable(false)
        .visible(true)
        .initialization_script(ROAM_SHIM)
        .build()?;
      let _ = win.set_ignore_cursor_events(true);

      // 托盘：推迟到主窗口首帧之后在主线程按需构建（惰性加载界面：菜单构建与 StatusNotifier 注册
      // 不占启动关键路径）。
      {
        let handle2 = handle.clone();
        std::thread::spawn(move || {
          std::thread::sleep(Duration::from_millis(180));
          let app2 = handle2.clone();
          let _ = handle2.run_on_main_thread(move || create_tray(&app2));
        });
      }

      // 全局光标轮询（36 ms）：把光标相对窗口坐标喂给渲染端，由其按轮廓判定是否命中
      {
        let (app2, arc2) = (handle.clone(), arc.clone());
        std::thread::spawn(move || loop {
          std::thread::sleep(Duration::from_millis(36));
          if app2.get_webview_window("main").is_none() {
            break;
          }
          if selftest {
            continue;
          }
          let (can_hit, w) = {
            let st = arc2.lock().unwrap();
            if st.fallback || !st.ready {
              continue;
            }
            (st.can_hit, st.w)
          };
          let Some(win) = app2.get_webview_window("main") else { continue };
          let (Ok(pos), Ok(cur)) = (win.outer_position(), app2.cursor_position()) else { continue };
          let sf = win.scale_factor().unwrap_or(1.0);
          let (wx, wy) = (pos.x as f64 / sf, pos.y as f64 / sf);
          let (px, py) = (cur.x / sf, cur.y / sf);
          if can_hit || (px >= wx && px < wx + w && py >= wy + MARGIN && py < wy + MARGIN + w) {
            emit(&app2, "hit", json!({ "x": px - wx, "y": py - wy - MARGIN }));
          }
        });
      }

      // 空闲轮询（1.6 s）：系统空闲 ≥ 180 s 或刚苏醒（< 4 s）时通知渲染端
      {
        let (app2, arc2) = (handle.clone(), arc.clone());
        std::thread::spawn(move || loop {
          std::thread::sleep(Duration::from_millis(1600));
          let go = {
            let st = arc2.lock().unwrap();
            st.ready && st.auto_sleep && !st.panel && !st.invitation && !st.fallback && !st.selftest
          };
          if !go {
            continue;
          }
          if let Some(sec) = idle_seconds() {
            if sec >= 180 || sec < 4 {
              emit(&app2, "idleTime", json!(sec));
            }
          }
        });
      }

      // 自测（--roam-check）：精简自测，等 wx 就绪后驱动事件并断言标签
      if selftest {
        let (app2, arc2) = (handle.clone(), arc.clone());
        std::thread::spawn(move || {
          {
            let app3 = app2.clone();
            let fin = finished2.clone();
            std::thread::spawn(move || {
              std::thread::sleep(Duration::from_secs(110));
              if !fin.load(Ordering::SeqCst) {
                eprintln!("Playback timeout");
                app3.exit(1);
              }
            });
          }
          match run_selftest(app2.clone(), arc2, finished2.clone()) {
            Ok(()) => app2.exit(0),
            Err(e) => {
              eprintln!("SELFTEST FAIL: {e}");
              app2.exit(1);
            }
          }
        });
      }
      Ok(())
    })
    .on_menu_event(|app, ev| on_menu(app, ev.id().0.as_str()))
    .on_window_event(|window, event| {
      let label = window.label().to_string();
      match event {
        tauri::WindowEvent::Destroyed => {
          let app = window.app_handle();
          let arc = app.state::<Shared>().0.clone();
          match label.as_str() {
            "invite" => {
              let mut st = arc.lock().unwrap();
              if !st.invitation {
                return;
              }
              st.invitation = false;
              let answer = std::mem::replace(&mut st.answer, "cancel".into());
              drop(st);
              emit(app, "resume", Value::Null);
              emit(app, "answer", json!(answer));
            }
            "choose" => {
              let mut st = arc.lock().unwrap();
              if !st.panel {
                return;
              }
              st.panel = false;
              drop(st);
              emit(app, "resume", Value::Null);
            }
            "main" => {
              arc.lock().unwrap().ready = false;
            }
            _ => {}
          }
        }
        tauri::WindowEvent::Focused(false) if label == "invite" => {
          // 失焦即取消（与原 Electron 版一致）；自测时不启用，避免无 WM 的 Xvfb 里误关
          let arc = window.app_handle().state::<Shared>().0.clone();
          if !arc.lock().unwrap().selftest {
            if let Some(w) = window.app_handle().get_webview_window("invite") {
              let _ = w.close();
            }
          }
        }
        _ => {}
      }
    })
    .invoke_handler(tauri::generate_handler![
      roam_debug,
      roam_init,
      roam_ready,
      roam_status,
      roam_place,
      roam_hit,
      roam_pick,
      roam_invite,
      roam_menu,
      roam_answer,
      roam_picked,
      roam_config_get,
      roam_config_set
    ])
    .build(tauri::generate_context!())
    .expect("error while building XiaoFanix")
    .run(|_app_handle, _event| {});
}

