//! XFPK 运行时存储：索引常驻内存，素材按需从归档偏移处读取并 zstd 解压；
//! 解压工作由固定大小的线程池并行执行（多个请求 / 预取可同时解压不同素材），
//! 同一素材的并发请求合并为一次解压（single-flight），解压结果进入有上限的 LRU 缓存。

use crate::xfpk::Archive;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

struct Slot {
  state: Mutex<Option<Result<Arc<Vec<u8>>, String>>>,
  cv: Condvar,
}

impl Default for Slot {
  fn default() -> Self {
    Slot { state: Mutex::new(None), cv: Condvar::new() }
  }
}

struct Inner {
  /// 路径 → (解压后的字节, 最近使用序号)
  cache: HashMap<String, (Arc<Vec<u8>>, u64)>,
  tick: u64,
  bytes: usize,
  /// 正在解压的路径 → 等待槽（并发请求共享结果）
  loading: HashMap<String, Arc<Slot>>,
}

impl Default for Inner {
  fn default() -> Self {
    Inner { cache: HashMap::new(), tick: 0, bytes: 0, loading: HashMap::new() }
  }
}

struct Shared {
  archive: Archive,
  budget: usize,
  inner: Mutex<Inner>,
  decodes: AtomicU64,
  hits: AtomicU64,
  decode_nanos: AtomicU64,
  misses: AtomicU64,
}

pub struct Store {
  shared: Arc<Shared>,
  tx: Sender<String>,
  pub workers: usize,
  pub budget: usize,
}

impl Store {
  /// `workers` 个解压线程；`budget` 为解压后字节的 LRU 缓存上限（字节）。
  pub fn new(archive: Archive, workers: usize, budget: usize) -> Store {
    let workers = workers.max(1);
    let (tx, rx) = channel::<String>();
    let rx = Arc::new(Mutex::new(rx));
    let shared = Arc::new(Shared {
      archive,
      budget: budget.max(1 << 20),
      inner: Mutex::new(Inner::default()),
      decodes: AtomicU64::new(0),
      hits: AtomicU64::new(0),
      decode_nanos: AtomicU64::new(0),
      misses: AtomicU64::new(0),
    });
    for i in 0..workers {
      let shared = shared.clone();
      let rx = rx.clone();
      let _ = thread::Builder::new().name(format!("xfpk-decode-{i}")).spawn(move || loop {
        let path = {
          // 持有接收端锁阻塞等待任务：任务到达后立刻取走并释放锁，下一位线程继续等待。
          let guard = rx.lock().unwrap();
          match guard.recv() {
            Ok(p) => p,
            Err(_) => break, // Store 已释放
          }
        };
        process(&shared, path);
      });
    }
    Store { shared, tx, workers, budget }
  }

  pub fn archive(&self) -> &Archive {
    &self.shared.archive
  }

  /// 读取（必要时解压）一个素材；不存在返回 Err("not found")。
  pub fn get(&self, path: &str) -> Result<Arc<Vec<u8>>, String> {
    let (slot, schedule) = {
      let mut inner = self.shared.inner.lock().unwrap();
      inner.tick += 1;
      let tick = inner.tick;
      if let Some((data, last)) = inner.cache.get_mut(path) {
        *last = tick;
        self.shared.hits.fetch_add(1, Ordering::Relaxed);
        return Ok(data.clone());
      }
      if let Some(slot) = inner.loading.get(path) {
        (slot.clone(), false)
      } else {
        if !self.shared.archive.entries.contains_key(path) {
          return Err("not found".into());
        }
        let slot = Arc::new(Slot::default());
        inner.loading.insert(path.to_string(), slot.clone());
        self.shared.misses.fetch_add(1, Ordering::Relaxed);
        (slot, true)
      }
    };
    if schedule {
      if self.tx.send(path.to_string()).is_err() {
        // 工作线程已退出（理论上只会在关闭时发生）：退化为主线程内联解压
        process(&self.shared, path.to_string());
      }
    }
    let mut state = slot.state.lock().unwrap();
    while state.is_none() {
      state = slot.cv.wait(state).unwrap();
    }
    state.clone().unwrap()
  }

  /// 后台预取（不阻塞调用方，不等待结果）：把常用素材塞进同一个解压线程池。
  pub fn prefetch(&self, paths: &[&str]) {
    for p in paths {
      let schedule = {
        let mut inner = self.shared.inner.lock().unwrap();
        if inner.cache.contains_key(*p) || inner.loading.contains_key(*p) || !self.shared.archive.entries.contains_key(*p) {
          false
        } else {
          inner.loading.insert((*p).to_string(), Arc::new(Slot::default()));
          true
        }
      };
      if schedule {
        let _ = self.tx.send((*p).to_string());
      }
    }
  }

  pub fn cached_bytes(&self) -> usize {
    self.shared.inner.lock().unwrap().bytes
  }

  pub fn cached_files(&self) -> usize {
    self.shared.inner.lock().unwrap().cache.len()
  }

  /// (命中数, 解压次数, 解压总耗时纳秒, 未命中数)
  pub fn stats(&self) -> (u64, u64, u64, u64) {
    (
      self.shared.hits.load(Ordering::Relaxed),
      self.shared.decodes.load(Ordering::Relaxed),
      self.shared.decode_nanos.load(Ordering::Relaxed),
      self.shared.misses.load(Ordering::Relaxed),
    )
  }

  pub fn stats_line(&self) -> String {
    let (hits, decodes, nanos, misses) = self.stats();
    let a = &self.shared.archive;
    format!(
      "xfpk: {} files, raw {:.2} MiB -> archive {:.2} MiB (index {} B), zstd {} / raw {}, workers {}, cache {:.2}/{:.2} MiB ({} files), hits {} / misses {} / decodes {} / decode {:.1} ms",
      a.entry_count(),
      a.raw_total as f64 / 1048576.0,
      (a.comp_total + a.index_len + 32) as f64 / 1048576.0,
      a.index_len,
      a.zstd_files,
      a.raw_files,
      self.workers,
      self.cached_bytes() as f64 / 1048576.0,
      self.budget as f64 / 1048576.0,
      self.cached_files(),
      hits,
      misses,
      decodes,
      nanos as f64 / 1_000_000.0
    )
  }
}

fn process(shared: &Shared, path: String) {
  let t0 = Instant::now();
  let res = match shared.archive.entries.get(&path) {
    Some(e) => shared.archive.read_raw(e).map(Arc::new).map_err(|err| format!("{path}: {err}")),
    None => Err(format!("{path}: not found")),
  };
  shared.decodes.fetch_add(1, Ordering::Relaxed);
  shared.decode_nanos.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
  let slot = {
    let mut inner = shared.inner.lock().unwrap();
    let slot = inner.loading.remove(&path);
    if let Ok(data) = &res {
      let sz = data.len();
      inner.tick += 1;
      let tick = inner.tick;
      if sz <= shared.budget {
        if let Some((old, _)) = inner.cache.insert(path.clone(), (data.clone(), tick)) {
          inner.bytes = inner.bytes.saturating_sub(old.len());
        }
        inner.bytes += sz;
        // LRU 淘汰：移除最久未使用的条目（刚插入的 tick 最大，不会被选中）
        while inner.bytes > shared.budget && inner.cache.len() > 1 {
          let victim = inner
            .cache
            .iter()
            .filter(|(k, _)| k.as_str() != path.as_str())
            .min_by_key(|(_, (_, last))| *last)
            .map(|(k, _)| k.clone());
          match victim {
            Some(v) => {
              if let Some((old, _)) = inner.cache.remove(&v) {
                inner.bytes = inner.bytes.saturating_sub(old.len());
              }
            }
            None => break,
          }
        }
      }
    }
    slot
  };
  if let Some(slot) = slot {
    let mut st = slot.state.lock().unwrap();
    *st = Some(res);
    slot.cv.notify_all();
  }
}