//! XFPK v1 — XiaoFanix 资源归档格式。
//!
//! 布局（全部小端）：
//! ```text
//! ┌ 文件头 32 B ─────────────────────────────────────────────┐
//! │ magic[8] = "XFPKv1\0\0"                                  │
//! │ index_offset: u64 (= 32)                                 │
//! │ index_len:    u64                                        │
//! │ flags:        u64 (保留 = 0)                              │
//! ├ 索引 index_len B ────────────────────────────────────────┤
//! │ count: u32                                               │
//! │ entry × count：                                           │
//! │   path_len: u16, path[utf8]                              │
//! │   flags: u8（bit0=zstd；否则原样存储）                      │
//! │   crc32: u32（解压后原始字节的 CRC-32）                     │
//! │   raw_len: u64, comp_len: u64, data_offset: u64          │
//! ├ 数据区（每块 8 字节对齐）──────────────────────────────────┤
//! │ 每素材独立一块：zstd 帧（或原样字节）                        │
//! └──────────────────────────────────────────────────────────┘
//! ```
//! 运行时不整包解压：读索引后在 HTTP 请求到来时按偏移 `pread` 单个素材并解压，
//! 因此只加载真正用到的动作视频与行走帧。

use crc32fast::Hasher;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

pub const MAGIC: &[u8; 8] = b"XFPKv1\0\0";
pub const HEADER_LEN: u64 = 32;
pub const FLAG_ZSTD: u8 = 1;
const ALIGN: u64 = 8;
const ENTRY_FIXED: usize = 1 + 4 + 8 + 8 + 8; // flags + crc32 + raw + comp + offset
const TEXT_EXTS: &[&str] = &["html", "js", "css", "json", "svg", "txt", "md"];

#[derive(Clone, Debug)]
pub struct Entry {
  pub path: String,
  pub flags: u8,
  pub crc32: u32,
  pub raw_len: u64,
  pub comp_len: u64,
  pub data_offset: u64,
}

pub struct Archive {
  file: File,
  pub entries: HashMap<String, Entry>,
  pub raw_total: u64,
  pub comp_total: u64,
  pub zstd_files: usize,
  pub raw_files: usize,
  pub index_len: u64,
}

fn align8(v: u64) -> u64 {
  (v + ALIGN - 1) & !(ALIGN - 1)
}

fn corrupt(msg: &str) -> io::Error {
  io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

fn read_u16(b: &[u8], at: &mut usize) -> io::Result<u16> {
  if *at + 2 > b.len() {
    return Err(corrupt("truncated index (u16)"));
  }
  let v = u16::from_le_bytes([b[*at], b[*at + 1]]);
  *at += 2;
  Ok(v)
}
fn read_u32(b: &[u8], at: &mut usize) -> io::Result<u32> {
  if *at + 4 > b.len() {
    return Err(corrupt("truncated index (u32)"));
  }
  let v = u32::from_le_bytes(b[*at..*at + 4].try_into().unwrap());
  *at += 4;
  Ok(v)
}
fn read_u64(b: &[u8], at: &mut usize) -> io::Result<u64> {
  if *at + 8 > b.len() {
    return Err(corrupt("truncated index (u64)"));
  }
  let v = u64::from_le_bytes(b[*at..*at + 8].try_into().unwrap());
  *at += 8;
  Ok(v)
}

impl Archive {
  pub fn open(path: &Path) -> io::Result<Archive> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut head = [0u8; HEADER_LEN as usize];
    file.read_exact(&mut head)?;
    if &head[0..8] != MAGIC {
      return Err(corrupt("bad XFPK magic"));
    }
    let mut at = 8;
    let index_offset = read_u64(&head, &mut at)?;
    let index_len = read_u64(&head, &mut at)?;
    if index_offset < HEADER_LEN || index_offset.saturating_add(index_len) > file_len || index_len > 32 * 1024 * 1024 {
      return Err(corrupt("bad index bounds"));
    }
    let mut index = vec![0u8; index_len as usize];
    file.seek(SeekFrom::Start(index_offset))?;
    file.read_exact(&mut index)?;
    let mut at = 0usize;
    let count = read_u32(&index, &mut at)? as usize;
    let mut entries = HashMap::with_capacity(count);
    let mut raw_total = 0u64;
    let mut comp_total = 0u64;
    let (mut zstd_files, mut raw_files) = (0usize, 0usize);
    for _ in 0..count {
      let plen = read_u16(&index, &mut at)? as usize;
      if at + plen > index.len() {
        return Err(corrupt("truncated index path"));
      }
      let path = std::str::from_utf8(&index[at..at + plen]).map_err(|_| corrupt("non-utf8 path"))?.to_string();
      at += plen;
      if path.is_empty() || path.starts_with('/') || path.split('/').any(|c| c == ".." || c == "\\" || c.is_empty()) {
        return Err(corrupt("unsafe path in archive"));
      }
      if at + ENTRY_FIXED > index.len() {
        return Err(corrupt("truncated entry"));
      }
      let flags = index[at];
      at += 1;
      let crc32 = read_u32(&index, &mut at)?;
      let raw_len = read_u64(&index, &mut at)?;
      let comp_len = read_u64(&index, &mut at)?;
      let data_offset = read_u64(&index, &mut at)?;
      if data_offset < HEADER_LEN || data_offset.saturating_add(comp_len) > file_len {
        return Err(corrupt("data out of bounds"));
      }
      if flags & FLAG_ZSTD != 0 { zstd_files += 1 } else { raw_files += 1 }
      raw_total += raw_len;
      comp_total += comp_len;
      entries.insert(path.clone(), Entry { path, flags, crc32, raw_len, comp_len, data_offset });
    }
    Ok(Archive { file, entries, raw_total, comp_total, zstd_files, raw_files, index_len })
  }

  pub fn entry_count(&self) -> usize {
    self.entries.len()
  }

  /// 按偏移读取单个素材，必要时 zstd 解压，并校验长度与 CRC-32。
  pub fn read_raw(&self, e: &Entry) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; e.comp_len as usize];
    read_exact_at(&self.file, &mut buf, e.data_offset)?;
    let raw = if e.flags & FLAG_ZSTD != 0 {
      let mut out = vec![0u8; e.raw_len as usize];
      let n = zstd::bulk::decompress_to_buffer(&buf, &mut out).map_err(|err| corrupt(&format!("zstd decode failed: {err}")))?;
      out.truncate(n);
      out
    } else {
      buf
    };
    if raw.len() as u64 != e.raw_len {
      return Err(corrupt("raw length mismatch"));
    }
    if crc32fast::hash(&raw) != e.crc32 {
      return Err(corrupt("crc32 mismatch"));
    }
    Ok(raw)
  }
}

#[cfg(unix)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut off: u64) -> io::Result<()> {
  use std::os::unix::fs::FileExt;
  while !buf.is_empty() {
    match file.read_at(buf, off) {
      Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "archive truncated")),
      Ok(n) => {
        let rest = {
          let (_, r) = buf.split_at_mut(n);
          r
        };
        buf = rest;
        off += n as u64;
      }
      Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
      Err(e) => return Err(e),
    }
  }
  Ok(())
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut off: u64) -> io::Result<()> {
  use std::os::windows::fs::FileExt;
  let mut file = file.try_clone()?;
  while !buf.is_empty() {
    match file.seek_read(buf, off) {
      Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "archive truncated")),
      Ok(n) => {
        let rest = {
          let (_, r) = buf.split_at_mut(n);
          r
        };
        buf = rest;
        off += n as u64;
      }
      Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
      Err(e) => return Err(e),
    }
  }
  Ok(())
}

// ───────────────────────────── 打包 ─────────────────────────────

pub struct PackStats {
  pub files: usize,
  pub raw_bytes: u64,
  pub archive_bytes: u64,
  pub index_bytes: u64,
  pub zstd_files: usize,
  pub raw_files: usize,
  pub threads: usize,
  pub elapsed_ms: u128,
}

fn collect_files(root: &Path) -> io::Result<Vec<(String, PathBuf)>> {
  fn walk(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) -> io::Result<()> {
    for item in fs::read_dir(dir)? {
      let item = item?;
      let name = item.file_name().to_string_lossy().into_owned();
      let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
      let ft = item.file_type()?;
      if ft.is_dir() {
        walk(&item.path(), &rel, out)?;
      } else if ft.is_file() {
        out.push((rel, item.path()));
      }
    }
    Ok(())
  }
  let mut out = Vec::new();
  walk(root, "", &mut out)?;
  out.sort_by(|a, b| a.0.cmp(&b.0));
  Ok(out)
}

struct Compressed {
  flags: u8,
  crc32: u32,
  raw_len: u64,
  data: Vec<u8>,
}

fn compress_one(bytes: &[u8], level_override: Option<i32>, rel: &str) -> io::Result<Compressed> {
  let crc = crc32fast::hash(bytes);
  let ext = rel.rsplit('.').next().unwrap_or("");
  let is_text = TEXT_EXTS.iter().any(|e| *e == ext);
  let level = level_override.unwrap_or(if is_text { 19 } else { 3 });
  let z = zstd::bulk::compress(bytes, level)?;
  if (z.len() as u64) < bytes.len() as u64 {
    Ok(Compressed { flags: FLAG_ZSTD, crc32: crc, raw_len: bytes.len() as u64, data: z })
  } else {
    Ok(Compressed { flags: 0, crc32: crc, raw_len: bytes.len() as u64, data: bytes.to_vec() })
  }
}

fn index_size(entries: &[(&str, &Compressed)]) -> u64 {
  let mut n = 4u64;
  for (path, _) in entries {
    n += 2 + path.len() as u64 + ENTRY_FIXED as u64;
  }
  n
}

fn write_index<W: Write>(w: &mut W, entries: &[Entry]) -> io::Result<()> {
  w.write_all(&(entries.len() as u32).to_le_bytes())?;
  for e in entries {
    w.write_all(&(e.path.len() as u16).to_le_bytes())?;
    w.write_all(e.path.as_bytes())?;
    w.write_all(&[e.flags])?;
    w.write_all(&e.crc32.to_le_bytes())?;
    w.write_all(&e.raw_len.to_le_bytes())?;
    w.write_all(&e.comp_len.to_le_bytes())?;
    w.write_all(&e.data_offset.to_le_bytes())?;
  }
  Ok(())
}

/// 把 `src` 目录下全部文件打成一个 XFPK：每素材独立 zstd 压缩、索引带偏移表，`threads` 个线程并行压缩。
pub fn pack_dir(src: &Path, out: &Path, threads: usize, level_override: Option<i32>) -> io::Result<PackStats> {
  let t0 = Instant::now();
  let files = collect_files(src)?;
  if files.is_empty() {
    return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty source directory"));
  }
  let threads = if threads == 0 { std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2) } else { threads }.clamp(1, 64);
  let mut slots: Vec<OnceLock<io::Result<Compressed>>> = (0..files.len()).map(|_| OnceLock::new()).collect();
  let next = AtomicUsize::new(0);
  std::thread::scope(|s| {
    for _ in 0..threads {
      s.spawn(|| loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        if i >= files.len() {
          break;
        }
        let (rel, path) = &files[i];
        let res = fs::read(path).and_then(|bytes| compress_one(&bytes, level_override, rel));
        let _ = slots[i].set(res);
      });
    }
  });
  let mut comps: Vec<(&str, Compressed)> = Vec::with_capacity(files.len());
  for (i, (rel, _)) in files.iter().enumerate() {
    let res = slots[i]
      .take() // OnceLock::take 需要 &mut
      .unwrap_or_else(|| unreachable!("worker slot filled"));
    let owned = res.map_err(|e| io::Error::new(e.kind(), e.to_string()))?;
    comps.push((rel.as_str(), owned));
  }
  let mut raw_bytes = 0u64;
  let mut zstd_files = 0usize;
  let mut raw_files = 0usize;
  for (_, c) in &comps {
    raw_bytes += c.raw_len;
    if c.flags & FLAG_ZSTD != 0 { zstd_files += 1 } else { raw_files += 1 }
  }
  let comp_pairs: Vec<(&str, &Compressed)> = comps.iter().map(|(p, c)| (*p, c)).collect();
  let index_len = index_size(&comp_pairs);
  let data_start = align8(HEADER_LEN + index_len);
  let mut cursor = data_start;
  let mut entries: Vec<Entry> = Vec::with_capacity(comps.len());
  for (path, c) in &comps {
    cursor = align8(cursor);
    entries.push(Entry {
      path: (*path).to_string(),
      flags: c.flags,
      crc32: c.crc32,
      raw_len: c.raw_len,
      comp_len: c.data.len() as u64,
      data_offset: cursor,
    });
    cursor += c.data.len() as u64;
  }
  let archive_bytes = cursor;
  if let Some(dir) = out.parent() {
    if !dir.as_os_str().is_empty() {
      fs::create_dir_all(dir)?;
    }
  }
  let tmp = out.with_extension("xfpk.tmp");
  {
    let f = File::create(&tmp)?;
    let mut w = BufWriter::with_capacity(1 << 20, f);
    let mut head = [0u8; HEADER_LEN as usize];
    head[0..8].copy_from_slice(MAGIC);
    head[8..16].copy_from_slice(&HEADER_LEN.to_le_bytes());
    head[16..24].copy_from_slice(&index_len.to_le_bytes());
    w.write_all(&head)?;
    write_index(&mut w, &entries)?;
    let mut written = HEADER_LEN + index_len;
    let pad = data_start - written;
    if pad > 0 {
      w.write_all(&vec![0u8; pad as usize])?;
    }
    written = data_start;
    for (e, (_, c)) in entries.iter().zip(comps.iter()) {
      let gap = e.data_offset - written;
      if gap > 0 {
        w.write_all(&vec![0u8; gap as usize])?;
      }
      w.write_all(&c.data)?;
      written = e.data_offset + e.comp_len;
    }
    w.flush()?;
  }
  fs::rename(&tmp, out)?;
  Ok(PackStats {
    files: entries.len(),
    raw_bytes,
    archive_bytes,
    index_bytes: index_len,
    zstd_files,
    raw_files,
    threads,
    elapsed_ms: t0.elapsed().as_millis(),
  })
}

/// 多线程全量校验：逐个解压并核对 CRC-32（用于构建后自检与基准测速）。
pub fn verify_archive(path: &Path, threads: usize) -> io::Result<(usize, u64, u128)> {
  let t0 = Instant::now();
  let arc = Archive::open(path)?;
  let list: Vec<Entry> = arc.entries.values().cloned().collect();
  let threads = if threads == 0 { std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2) } else { threads }.clamp(1, 64);
  let next = AtomicUsize::new(0);
  let err: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
  let total = AtomicUsize::new(0);
  // File 可按位置读，无需可变借用；unix 下 FileExt::read_at 只需要 &File，此处通过共享引用访问。
  let arc_ref = &arc;
  std::thread::scope(|s| {
    for _ in 0..threads {
      s.spawn(|| loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        if i >= list.len() {
          break;
        }
        match arc_ref.read_raw(&list[i]) {
          Ok(bytes) => {
            total.fetch_add(bytes.len(), Ordering::Relaxed);
          }
          Err(e) => {
            let mut slot = err.lock().unwrap();
            if slot.is_none() {
              *slot = Some(format!("{}: {e}", list[i].path));
            }
            break;
          }
        }
      });
    }
  });
  if let Some(e) = err.lock().unwrap().take() {
    return Err(corrupt(&e));
  }
  Ok((list.len(), total.load(Ordering::Relaxed) as u64, t0.elapsed().as_millis()))
}

/// 一个方便的小工具：给 CRC 计算做流式封装（当前未用，保留给未来大文件）。
#[allow(dead_code)]
pub fn crc_reader<R: Read>(mut r: R) -> io::Result<(u32, u64)> {
  let mut h = Hasher::new();
  let mut buf = [0u8; 64 * 1024];
  let mut n = 0u64;
  loop {
    let k = r.read(&mut buf)?;
    if k == 0 {
      break;
    }
    h.update(&buf[..k]);
    n += k as u64;
  }
  Ok((h.finalize(), n))
}