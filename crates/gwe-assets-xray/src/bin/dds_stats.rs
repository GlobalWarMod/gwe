//! `gwe-assets-xray` DDS header scan: mip levels, formats, base vs full mip
//! chain size (`R-4` prep, native BC upload + mips).
//!
//! ```text
//! cargo run --release -p gwe-assets-xray --bin dds_stats -- [gamedata_root] [subdir ...]
//! ```
//!
//! Default root `D:\Games\GlobalWarRust\gamedata`, default subdirs `textures`
//! and `levels`. Only the first 256 bytes of every `.dds` are read (header +
//! DX10 extension); the mip chain is validated against the real file size.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use gwe_assets_xray::dds::DdsFile;

const DEFAULT_ROOT: &str = r"D:\Games\GlobalWarRust\gamedata";
const HEADER_PREFIX: usize = 256;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = args
        .first()
        .cloned()
        .unwrap_or_else(|| DEFAULT_ROOT.to_string());
    let dirs: Vec<String> = if args.len() > 1 {
        args[1..].to_vec()
    } else {
        vec!["textures".to_string(), "levels".to_string()]
    };
    println!("gwe-assets-xray dds stats | root: {root}");
    for d in &dirs {
        let path = Path::new(&root).join(d);
        if !path.is_dir() {
            println!("\n== {d}: not a directory ({})", path.display());
            continue;
        }
        let mut files: Vec<PathBuf> = Vec::new();
        collect_dds(&path, &mut files);
        files.sort();
        scan(&d, &files);
    }
}

fn collect_dds(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_dds(&p, out);
        } else if p
            .extension()
            .map(|e| e.eq_ignore_ascii_case("dds"))
            .unwrap_or(false)
        {
            out.push(p);
        }
    }
}

struct Acc {
    files: u64,
    base_bytes: u64,
    chain_bytes: u64,
    expected_bytes: u64,
    rgba8_base: u64,
    mips: u64,
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn scan(label: &str, files: &[PathBuf]) {
    println!("\n== {label}: {} .dds files", files.len());
    let t = Instant::now();
    let mut buf = vec![0u8; HEADER_PREFIX];
    let mut formats: BTreeMap<String, Acc> = BTreeMap::new();
    let mut mip_hist: BTreeMap<u32, u32> = BTreeMap::new();
    let mut dim_hist: BTreeMap<u32, u32> = BTreeMap::new();
    let mut class_files: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut class_bytes: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut declared_zero = 0u64;
    let mut multi_files = 0u64;
    let mut multi_base = 0u64;
    let mut multi_chain = 0u64;
    let mut single_files = 0u64;
    let mut single_bytes = 0u64;
    let mut declared_gt_full = 0u64;
    let mut truncated = 0u64;
    let mut unsupported = 0u64;
    let mut errors = 0u64;
    let mut total_file_bytes = 0u64;
    let mut acc = Acc {
        files: 0,
        base_bytes: 0,
        chain_bytes: 0,
        expected_bytes: 0,
        rgba8_base: 0,
        mips: 0,
    };
    let mut read_errs = Vec::new();
    for (i, path) in files.iter().enumerate() {
        let Ok(meta) = std::fs::metadata(path) else {
            errors += 1;
            continue;
        };
        let len = meta.len();
        total_file_bytes += len;
        let want = (len as usize).min(buf.len());
        match std::fs::File::open(path) {
            Ok(mut f) => {
                use std::io::Read;
                if f.read_exact(&mut buf[..want]).is_err() {
                    errors += 1;
                    if read_errs.len() < 3 {
                        read_errs.push(format!("{}: read failed", path.display()));
                    }
                    continue;
                }
            }
            Err(e) => {
                errors += 1;
                if read_errs.len() < 3 {
                    read_errs.push(format!("{}: {e}", path.display()));
                }
                continue;
            }
        }
        let dds = match DdsFile::parse_header(&buf[..want]) {
            Ok(d) => d,
            Err(e) => {
                errors += 1;
                if read_errs.len() < 3 {
                    read_errs.push(format!("{}: {e}", path.display()));
                }
                continue;
            }
        };
        let chain = dds.mip_chain_for_len(len as usize);
        if dds.header.mipmap_count == 0 {
            declared_zero += 1;
        }
        if dds.header.mipmap_count > dds.full_mip_count() {
            declared_gt_full += 1;
        }
        if chain.truncated {
            truncated += 1;
        }
        if !chain.supported {
            unsupported += 1;
        }
        *mip_hist.entry(chain.levels).or_default() += 1;
        *dim_hist.entry(dds.header.width.max(dds.header.height)).or_default() += 1;
        let class = dds.format.name();
        *class_files.entry(class).or_default() += 1;
        *class_bytes.entry(class).or_default() += chain.total_bytes as u64;
        let key = dds.format_desc.clone();
        let slot = formats.entry(key).or_insert_with(|| Acc {
            files: 0,
            base_bytes: 0,
            chain_bytes: 0,
            expected_bytes: 0,
            rgba8_base: 0,
            mips: 0,
        });
        slot.files += 1;
        slot.base_bytes += chain.base_bytes as u64;
        slot.chain_bytes += chain.total_bytes as u64;
        slot.expected_bytes += chain.expected_bytes as u64;
        slot.rgba8_base += dds.header.width as u64 * dds.header.height as u64 * 4;
        slot.mips += chain.levels as u64;
        acc.files += 1;
        acc.base_bytes += chain.base_bytes as u64;
        acc.chain_bytes += chain.total_bytes as u64;
        acc.expected_bytes += chain.expected_bytes as u64;
        acc.rgba8_base += dds.header.width as u64 * dds.header.height as u64 * 4;
        acc.mips += chain.levels as u64;
        if chain.levels > 1 {
            multi_files += 1;
            multi_base += chain.base_bytes as u64;
            multi_chain += chain.total_bytes as u64;
        } else {
            single_files += 1;
            single_bytes += chain.total_bytes as u64;
        }
        let _ = i;
    }
    let elapsed = t.elapsed().as_secs_f64() * 1000.0;
    println!(
        "headers scanned: {} ok, {errors} errors, {} bytes on disk scan ({:.0} ms, {:.2} ms/file)",
        acc.files,
        mb(total_file_bytes),
        elapsed,
        elapsed / files.len().max(1) as f64
    );
    for e in &read_errs {
        println!("  error: {e}");
    }
    println!(
        "mip levels: avg {:.2} per file | dwMipMapCount == 0: {declared_zero} | mipmap_count > full chain: {declared_gt_full} | truncated chains: {truncated} | unsupported formats: {unsupported}",
        acc.mips as f64 / acc.files.max(1) as f64
    );
    println!(
        "mip chains: files with >1 level: {multi_files} (base {:.1} MB, chain {:.1} MB = x{:.3} of base) | single-level files: {single_files} ({:.1} MB)",
        mb(multi_base),
        mb(multi_chain),
        multi_chain as f64 / multi_base.max(1) as f64,
        mb(single_bytes)
    );
    println!(
        "mip count histogram: {}",
        hist_txt(&mip_hist, |k| format!("{k}"))
    );
    println!(
        "max dimension histogram: {}",
        hist_txt(&dim_hist, |k| format!("{k}px"))
    );
    println!(
        "format classes: {}",
        class_files
            .iter()
            .map(|(k, n)| format!(
                "{k} {n} files / {:.1} MB chain",
                mb(*class_bytes.get(k).unwrap_or(&0))
            ))
            .collect::<Vec<_>>()
            .join(" | ")
    );
    println!(
        "size: base level {:.1} MB (BC payload), full mip chain {:.1} MB (x{:.3} of base, base is {:.1}% of chain) | chain expected {:.1} MB | RGBA8 equivalent (base x4) {:.1} MB (BC base is {:.1}% of RGBA8)",
        mb(acc.base_bytes),
        mb(acc.chain_bytes),
        acc.chain_bytes as f64 / acc.base_bytes.max(1) as f64,
        acc.base_bytes as f64 / acc.chain_bytes.max(1) as f64 * 100.0,
        mb(acc.expected_bytes),
        mb(acc.rgba8_base),
        acc.base_bytes as f64 / acc.rgba8_base.max(1) as f64 * 100.0
    );
    println!();
    println!("  format | files | base MB | chain MB | chain/base | RGBA8 equiv MB");
    for (k, a) in &formats {
        println!(
            "  {k} | {} | {:.1} | {:.1} | x{:.3} | {:.1}",
            a.files,
            mb(a.base_bytes),
            mb(a.chain_bytes),
            a.chain_bytes as f64 / a.base_bytes.max(1) as f64,
            mb(a.rgba8_base)
        );
    }
}

fn hist_txt<K: std::fmt::Display>(hist: &BTreeMap<K, u32>, f: impl Fn(&K) -> String) -> String {
    hist.iter()
        .map(|(k, n)| format!("{}={n}", f(k)))
        .collect::<Vec<_>>()
        .join(", ")
}
