//! 配置系统：惰性读取 + 校验归一化 + 写回延迟合并（debounce）的原子持久化。
//!
//! - `ConfigStore::new(path)` 只记录路径，不做任何磁盘 I/O；
//! - 第一次 `get()/update()` 才读取 `preferences.json`（缺失或损坏时退回默认值）；
//! - `update()/set()` 只改内存并标脏，后台保存线程等待 ~350 ms 静默后把整份配置写到
//!   `preferences.json.tmp` 再原子 rename；`flush()` 可在退出前强制落盘。
//! 键名与 Electron 版 `preferences.json` 完全一致（`w / volume / dialogues / react /
//! autoSleep / intro / onTop / mode / at`）。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub const SIZES: [f64; 3] = [192.0, 254.0, 344.0];
pub const MODES: [&str; 3] = ["off", "free", "rail"];
pub const VOLUMES: [i64; 4] = [0, 35, 65, 100];

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct At {
  pub x: f64,
  pub y: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
  pub w: f64,
  pub volume: i64,
  pub dialogues: bool,
  pub react: bool,
  #[serde(rename = "autoSleep")]
  pub auto_sleep: bool,
  pub intro: bool,
  #[serde(rename = "onTop")]
  pub on_top: bool,
  pub mode: String,
  pub at: Option<At>,
}

impl Default for Config {
  fn default() -> Self {
    Config {
      w: 254.0,
      volume: 65,
      dialogues: true,
      react: true,
      auto_sleep: true,
      intro: false,
      on_top: true,
      mode: "off".into(),
      at: None,
    }
  }
}

impl Config {
  /// 校验并把非法值归一化为默认值（与 Electron 版加载逻辑一致）。
  pub fn normalize(&mut self) {
    if !SIZES.iter().any(|s| (*s - self.w).abs() < 0.5) {
      self.w = 254.0;
    }
    if !VOLUMES.contains(&self.volume) {
      self.volume = 65;
    }
    if !MODES.iter().any(|m| *m == self.mode) {
      self.mode = "off".into();
    }
    if let Some(a) = self.at {
      if !a.x.is_finite() || !a.y.is_finite() {
        self.at = None;
      }
    }
  }

  pub fn load_from(path: &Path) -> Config {
    let mut cfg = fs::read(path)
      .ok()
      .and_then(|b| serde_json::from_slice::<Config>(&b).ok())
      .unwrap_or_default();
    cfg.normalize();
    cfg
  }

  /// 原子写：先写 `.tmp` 再 rename。
  pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
      fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec(self).map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?)?;
    fs::rename(&tmp, path)
  }
}

struct Inner {
  loaded: bool,
  cfg: Config,
  dirty: bool,
}

pub struct ConfigStore {
  path: PathBuf,
  inner: Mutex<Inner>,
  tx: Sender<()>,
  /// 是否真的读写磁盘（`--roam-check` 等自测场景只保留内存态）
  persist: bool,
}

impl ConfigStore {
  pub fn new(path: PathBuf, persist: bool) -> Arc<ConfigStore> {
    let (tx, rx) = channel::<()>();
    let store = Arc::new(ConfigStore {
      path: path.clone(),
      inner: Mutex::new(Inner { loaded: false, cfg: Config::default(), dirty: false }),
      tx,
      persist,
    });
    let st = store.clone();
    let _ = thread::Builder::new().name("xf-config-save".into()).spawn(move || {
      // 写回合并：收到一次通知后等待 350 ms，把这段时间内的连续改动合并成一次落盘。
      while rx.recv().is_ok() {
        loop {
          match rx.recv_timeout(Duration::from_millis(350)) {
            Ok(()) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
          }
        }
        st.flush();
      }
    });
    store
  }

  pub fn path(&self) -> &Path {
    &self.path
  }

  fn ensure_loaded(&self, g: &mut Inner) {
    if g.loaded {
      return;
    }
    g.loaded = true;
    if self.persist {
      g.cfg = Config::load_from(&self.path);
    } else {
      g.cfg = Config::default();
    }
  }

  /// 读取当前配置快照（首次调用会惰性读取文件）。
  pub fn get(&self) -> Config {
    let mut g = self.inner.lock().unwrap();
    self.ensure_loaded(&mut g);
    g.cfg.clone()
  }

  /// 修改配置：立即生效于内存并标脏，磁盘写入延迟合并；返回修改后的快照。
  pub fn update(&self, f: impl FnOnce(&mut Config)) -> Config {
    let cfg = {
      let mut g = self.inner.lock().unwrap();
      self.ensure_loaded(&mut g);
      f(&mut g.cfg);
      g.cfg.normalize();
      g.dirty = true;
      g.cfg.clone()
    };
    let _ = self.tx.send(());
    cfg
  }

  /// 用整份快照覆盖（供主状态 remember() 使用）。
  pub fn set(&self, cfg: Config) -> Config {
    self.update(|c| *c = cfg)
  }

  /// 立刻落盘（若脏）。退出前调用。
  pub fn flush(&self) {
    let cfg = {
      let mut g = self.inner.lock().unwrap();
      if !g.dirty || !self.persist {
        g.dirty = false;
        return;
      }
      g.dirty = false;
      g.cfg.clone()
    };
    if let Err(e) = cfg.save_to(&self.path) {
      eprintln!("无法保存设置: {e}");
      if let Ok(mut g) = self.inner.lock() {
        g.dirty = true;
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::atomic::{AtomicUsize, Ordering};

  fn temp_file(tag: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
      "xfpk-config-test-{}-{}-{}",
      std::process::id(),
      tag,
      N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    dir.join("preferences.json")
  }

  #[test]
  fn defaults_and_normalize() {
    let mut c = Config::default();
    assert_eq!(c.w, 254.0);
    assert!(c.dialogues && c.react && c.auto_sleep && c.on_top && !c.intro);
    assert_eq!(c.mode, "off");
    c.w = 999.0;
    c.volume = 33;
    c.mode = "fly".into();
    c.at = Some(At { x: f64::NAN, y: 10.0 });
    c.normalize();
    assert_eq!(c, Config::default());
  }

  #[test]
  fn partial_json_fills_defaults() {
    let path = temp_file("partial");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, br#"{"w":344,"dialogues":false,"mode":"rail","onTop":false}"#).unwrap();
    let mut got = Config::load_from(&path);
    got.normalize();
    assert_eq!(got.w, 344.0);
    assert!(!got.dialogues);
    assert_eq!(got.mode, "rail");
    assert!(!got.on_top);
    assert!(got.react && got.auto_sleep && !got.intro);
  }

  #[test]
  fn lazy_load_and_debounced_write() {
    let path = temp_file("debounce");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    // 先写入旧配置，确认首次 get() 之前不读盘也能构造
    Config { w: 192.0, mode: "free".into(), ..Config::default() }.save_to(&path).unwrap();
    let store = ConfigStore::new(path.clone(), true);
    assert_eq!(store.get().w, 192.0);
    // 连续多次 update 只应合并为一次落盘；等待 700ms 后磁盘内容应为最后一次
    store.update(|c| c.w = 344.0);
    store.update(|c| c.volume = 35);
    store.update(|c| c.dialogues = false);
    assert_eq!(store.get().w, 344.0);
    thread::sleep(Duration::from_millis(900));
    let on_disk = Config::load_from(&path);
    assert_eq!(on_disk.w, 344.0);
    assert_eq!(on_disk.volume, 35);
    assert!(!on_disk.dialogues);
    assert_eq!(on_disk.mode, "free");
    // flush 立即可见
    store.update(|c| c.intro = true);
    store.flush();
    assert!(Config::load_from(&path).intro);
    // 非持久模式不写盘
    let p2 = temp_file("nopersist");
    let s2 = ConfigStore::new(p2.clone(), false);
    s2.update(|c| c.w = 192.0);
    s2.flush();
    assert!(!p2.exists());
  }
}