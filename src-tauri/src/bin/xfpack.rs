// xfpack — XiaoFanix 资源归档工具（多线程压缩打包 / 列出 / 全量校验）。
//
// 用法：
//   xfpack <源目录> <输出.xfpk> [--threads N] [--level L]
//   xfpack list <归档.xfpk>
//   xfpack verify <归档.xfpk> [--threads N]

use std::path::Path;
use std::process::ExitCode;
use xiaofanix_lib::xfpk::{pack_dir, verify_archive, Archive};

fn mib(n: u64) -> f64 {
  n as f64 / 1048576.0
}

fn main() -> ExitCode {
  let args: Vec<String> = std::env::args().skip(1).collect();
  let mut pos: Vec<String> = Vec::new();
  let mut threads: Option<usize> = None;
  let mut level: Option<i32> = None;
  let mut it = args.iter();
  while let Some(a) = it.next() {
    match a.as_str() {
      "--threads" => threads = it.next().and_then(|v| v.parse().ok()),
      "--level" => level = it.next().and_then(|v| v.parse().ok()),
      s if s.starts_with("--") => {}
      s => pos.push(s.to_string()),
    }
  }
  let pos: Vec<&str> = pos.iter().map(|s| s.as_str()).collect();
  match pos.as_slice() {
    ["list", file] => match Archive::open(Path::new(file)) {
      Ok(a) => {
        println!(
          "# {} files, index {} B, raw {:.2} MiB, archive {:.2} MiB, zstd {} / raw {}",
          a.entry_count(),
          a.index_len,
          mib(a.raw_total),
          mib(a.comp_total + a.index_len + 32),
          a.zstd_files,
          a.raw_files
        );
        let mut entries: Vec<_> = a.entries.values().collect();
        entries.sort_by(|x, y| x.path.cmp(&y.path));
        for e in entries {
          println!(
            "{:>10} -> {:>10}  @{:<12} {:<5} {}",
            e.raw_len,
            e.comp_len,
            e.data_offset,
            if e.flags & 1 != 0 { "zstd" } else { "raw" },
            e.path
          );
        }
        ExitCode::SUCCESS
      }
      Err(e) => {
        eprintln!("xfpack: cannot open {file}: {e}");
        ExitCode::FAILURE
      }
    },
    ["verify", file] => {
      let threads = threads.unwrap_or(0);
      match verify_archive(Path::new(file), threads) {
        Ok((n, bytes, ms)) => {
          let mib_total = mib(bytes);
          let mbs = if ms > 0 { mib_total / (ms as f64 / 1000.0) } else { 0.0 };
          println!(
            "XFPK VERIFY PASS: {n} files, {mib_total:.2} MiB decoded, {ms} ms ({mbs:.1} MiB/s), threads {}",
            if threads == 0 { std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2) } else { threads }
          );
          ExitCode::SUCCESS
        }
        Err(e) => {
          eprintln!("XFPK VERIFY FAIL: {e}");
          ExitCode::FAILURE
        }
      }
    }
    [src, out] | ["pack", src, out] => {
      let threads = threads.unwrap_or(0);
      match pack_dir(Path::new(src), Path::new(out), threads, level) {
        Ok(s) => {
          println!(
            "xfpack: {} files, {:.2} MiB raw -> {:.2} MiB archive ({:.1}%, index {} B), zstd {} / raw {}, threads {}, {} ms",
            s.files,
            mib(s.raw_bytes),
            mib(s.archive_bytes),
            if s.raw_bytes > 0 { s.archive_bytes as f64 * 100.0 / s.raw_bytes as f64 } else { 0.0 },
            s.index_bytes,
            s.zstd_files,
            s.raw_files,
            s.threads,
            s.elapsed_ms
          );
          ExitCode::SUCCESS
        }
        Err(e) => {
          eprintln!("xfpack: failed: {e}");
          ExitCode::FAILURE
        }
      }
    }
    _ => {
      eprintln!("用法:");
      eprintln!("  xfpack <源目录> <输出.xfpk> [--threads N] [--level L]");
      eprintln!("  xfpack list <归档.xfpk>");
      eprintln!("  xfpack verify <归档.xfpk> [--threads N]");
      ExitCode::from(2)
    }
  }
}