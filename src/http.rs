use std::collections::HashMap;
use std::fmt::Write as FmtWrite;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::index::{
    dir_display_name, file_kind, move_path_any_fs, parent_rel, sanitize_rel_path, unix_now,
    validate_single_name, FileIndex,
};
use crate::json::{escape_json_str, json_string, parse_json};
use crate::transcode::{is_4k_resolution, Quality, Transcoder};

const UI_HTML: &str = include_str!("ui.html");
const MAX_CONCURRENT_CONNS: usize = 64;
const MAX_BODY_BYTES: usize = 64 * 1024;

pub fn serve(
    bind_addr: &str,
    index: Arc<FileIndex>,
    transcoder: Arc<Transcoder>,
    active: Arc<AtomicUsize>,
    last_activity_unix: Arc<AtomicU64>,
    quiet: bool,
) -> Result<(), String> {
    let listener = TcpListener::bind(bind_addr)
        .map_err(|e| format!("failed to bind {}: {}", bind_addr, e))?;
    let started_unix = unix_now();
    let bind_shared = Arc::new(bind_addr.to_string());
    let usb_io = Arc::new(Mutex::new(Vec::<UsbIoStat>::new()));
    start_usb_io_sampler(Arc::clone(&usb_io));
    if !quiet {
        eprintln!(
            "quietfm listening on http://{} (transcode={})",
            bind_addr,
            transcoder.engine_name()
        );
    }

    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(_) => continue,
        };
        if active.load(Ordering::Relaxed) >= MAX_CONCURRENT_CONNS {
            let _ = write_simple_error(stream, 503, "Too Many Connections");
            continue;
        }
        let idx = Arc::clone(&index);
        let tc = Arc::clone(&transcoder);
        let act = Arc::clone(&active);
        let last_act = Arc::clone(&last_activity_unix);
        let bind_ref = Arc::clone(&bind_shared);
        let usb_ref = Arc::clone(&usb_io);
        act.fetch_add(1, Ordering::Relaxed);
        last_act.store(unix_now(), Ordering::Relaxed);
        thread::spawn(move || {
            let _ = handle_conn(stream, idx, tc, &act, &last_act, &bind_ref, started_unix, &usb_ref);
            last_act.store(unix_now(), Ordering::Relaxed);
            act.fetch_sub(1, Ordering::Relaxed);
        });
    }
    Ok(())
}

struct HttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn handle_conn(
    mut stream: TcpStream,
    index: Arc<FileIndex>,
    transcoder: Arc<Transcoder>,
    active_conns: &AtomicUsize,
    last_activity_unix: &AtomicU64,
    bind_addr: &str,
    started_unix: u64,
    usb_io: &Mutex<Vec<UsbIoStat>>,
) -> Result<(), ()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_nodelay(true);

    let req = match read_request(&mut stream) {
        Ok(r) => r,
        Err(_) => return Ok(()),
    };
    last_activity_unix.store(unix_now(), Ordering::Relaxed);

    if req.path == "/dav" || req.path.starts_with("/dav/") {
        handle_webdav(&mut stream, &index, &req);
        return Ok(());
    }

    if (req.method == "GET" || req.method == "HEAD") && req.path.starts_with("/api/video/hls/") {
        handle_video_hls_file(
            &mut stream,
            &transcoder,
            &req.path["/api/video/hls/".len()..],
            req.method == "HEAD",
        );
        return Ok(());
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_response(
                &mut stream,
                200,
                "text/html; charset=utf-8",
                UI_HTML.as_bytes(),
                &[("Cache-Control", "no-cache")],
            );
        }
        ("GET", "/api/status") => handle_status(
            &mut stream,
            &index,
            &transcoder,
            active_conns,
            bind_addr,
            started_unix,
            usb_io,
        ),
        ("GET", "/api/list") => handle_list(&mut stream, &index, &req.query),
        ("GET", "/api/search") => handle_search(&mut stream, &index, &req.query),
        ("GET", "/api/raw") | ("HEAD", "/api/raw") => {
            handle_raw(&mut stream, &index, &req.query, &req.headers, req.method == "HEAD");
        }
        ("GET", "/api/video/info") => handle_video_info(&mut stream, &index, &transcoder, &req.query),
        ("GET", "/api/video/thumb") => {
            handle_video_thumb(&mut stream, &index, &transcoder, &req.query);
        }
        ("GET", "/api/video/frame") => {
            handle_video_frame(&mut stream, &index, &transcoder, &req.query);
        }
        ("GET", "/api/video/stream") => {
            handle_video_stream(&mut stream, &index, &transcoder, &req.query);
        }
        ("POST", "/api/video/hls/start") => {
            handle_video_hls_start(&mut stream, &index, &transcoder, &req.body);
        }
        ("POST", "/api/video/hls/stop") => {
            handle_video_hls_stop(&mut stream, &transcoder, &req.body);
        }
        ("POST", "/api/sync") => handle_sync(&mut stream, &index, &req.body),
        ("POST", "/api/mkdir") => handle_mkdir(&mut stream, &index, &req.body),
        ("POST", "/api/rename") => handle_rename(&mut stream, &index, &req.body),
        ("POST", "/api/move") => handle_move(&mut stream, &index, &req.body),
        ("POST", "/api/delete") => handle_delete(&mut stream, &index, &req.body),
        _ => write_json_err(&mut stream, 404, "not found"),
    }
    Ok(())
}

#[derive(Clone)]
struct UsbIoStat {
    dev: String,
    mount: String,
    usb_speed_mbps: u32,
    max_bps: u64,
    read_bps: u64,
    write_bps: u64,
    bw_pct: u32,
    io_util_pct: u32,
}

#[cfg(target_os = "linux")]
fn detect_usb_speed_mbps(dev: &str) -> Option<u32> {
    let sys_path = fs::canonicalize(format!("/sys/block/{}", dev)).ok()?;
    let path_str = sys_path.to_string_lossy();
    if !path_str.contains("/usb") {
        return None;
    }
    let mut cur = sys_path.as_path();
    while let Some(parent) = cur.parent() {
        let sp = cur.join("speed");
        if let Ok(txt) = fs::read_to_string(&sp) {
            if let Ok(mbps) = txt.trim().parse::<u32>() {
                if mbps > 0 {
                    return Some(mbps);
                }
            }
        }
        cur = parent;
    }
    Some(480)
}

#[cfg(target_os = "linux")]
fn usb_effective_max_bps(mbps: u32) -> u64 {
    if mbps <= 480 {
        40 * 1024 * 1024 // USB 2.0 (~40 MB/s)
    } else if mbps <= 5000 {
        400 * 1024 * 1024 // USB 3.0 / 3.2 Gen1 (~400 MB/s)
    } else if mbps <= 10000 {
        950 * 1024 * 1024 // USB 3.2 Gen2 (~950 MB/s)
    } else {
        1800 * 1024 * 1024 // USB 3.2 Gen2x2+
    }
}

#[cfg(target_os = "linux")]
fn read_dev_mount_map() -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(txt) = fs::read_to_string("/proc/mounts") else {
        return map;
    };
    for line in txt.lines() {
        let mut parts = line.split_whitespace();
        let Some(src) = parts.next() else { continue };
        let Some(mp) = parts.next() else { continue };
        if let Some(dev_part) = src.strip_prefix("/dev/") {
            let base: String = dev_part
                .chars()
                .take_while(|c| !c.is_ascii_digit())
                .collect();
            if !base.is_empty() && mp.starts_with("/mnt/") {
                map.entry(base).or_insert_with(|| mp.to_string());
            }
        }
    }
    map
}

#[cfg(target_os = "linux")]
fn read_diskstats_raw() -> HashMap<String, (u64, u64, u64)> {
    let mut out = HashMap::new();
    let Ok(txt) = fs::read_to_string("/proc/diskstats") else {
        return out;
    };
    for line in txt.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 13 {
            continue;
        }
        let dev = cols[2];
        if !dev.starts_with("sd") || dev.chars().last().map(|c| c.is_ascii_digit()).unwrap_or(true) {
            continue;
        }
        let r_sec = cols[5].parse::<u64>().unwrap_or(0);
        let w_sec = cols[9].parse::<u64>().unwrap_or(0);
        let io_ms = cols[12].parse::<u64>().unwrap_or(0);
        out.insert(dev.to_string(), (r_sec, w_sec, io_ms));
    }
    out
}

fn start_usb_io_sampler(shared: Arc<Mutex<Vec<UsbIoStat>>>) {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = shared;
    }
    #[cfg(target_os = "linux")]
    {
        thread::spawn(move || {
            let mut prev = read_diskstats_raw();
            let mut prev_t = Instant::now();
            loop {
                thread::sleep(Duration::from_secs(2));
                let now = Instant::now();
                let dt_ms = now.duration_since(prev_t).as_millis().max(1) as u64;
                let cur = read_diskstats_raw();
                let mounts = read_dev_mount_map();
                let mut stats = Vec::new();
                let mut devs: Vec<String> = cur.keys().cloned().collect();
                devs.sort();
                for dev in devs {
                    let Some(speed_mbps) = detect_usb_speed_mbps(&dev) else {
                        continue;
                    };
                    let (r2, w2, io2) = cur[&dev];
                    let (r1, w1, io1) = prev.get(&dev).copied().unwrap_or((r2, w2, io2));
                    let dr_bytes = r2.saturating_sub(r1).saturating_mul(512);
                    let dw_bytes = w2.saturating_sub(w1).saturating_mul(512);
                    let dio_ms = io2.saturating_sub(io1);
                    let read_bps = dr_bytes.saturating_mul(1000) / dt_ms;
                    let write_bps = dw_bytes.saturating_mul(1000) / dt_ms;
                    let total_bps = read_bps.saturating_add(write_bps);
                    let max_bps = usb_effective_max_bps(speed_mbps);
                    let bw_pct = if max_bps > 0 {
                        ((total_bps.saturating_mul(100) + max_bps / 2) / max_bps).min(100) as u32
                    } else {
                        0
                    };
                    let io_util_pct = ((dio_ms.saturating_mul(100) + dt_ms / 2) / dt_ms).min(100) as u32;
                    let mount = mounts.get(&dev).cloned().unwrap_or_default();
                    stats.push(UsbIoStat {
                        dev,
                        mount,
                        usb_speed_mbps: speed_mbps,
                        max_bps,
                        read_bps,
                        write_bps,
                        bw_pct,
                        io_util_pct,
                    });
                }
                if let Ok(mut g) = shared.lock() {
                    *g = stats;
                }
                prev = cur;
                prev_t = now;
            }
        });
    }
}

struct MountStat {
    mount: String,
    total_bytes: u64,
    used_bytes: u64,
    avail_bytes: u64,
    used_pct: u32,
}

fn read_process_rss_kb() -> u64 {
    let Ok(txt) = fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in txt.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(num) = rest.split_whitespace().next() {
                if let Ok(v) = num.parse::<u64>() {
                    return v;
                }
            }
        }
    }
    0
}

fn read_sys_mem_kb() -> (u64, u64) {
    let Ok(txt) = fs::read_to_string("/proc/meminfo") else {
        return (0, 0);
    };
    let mut total = 0u64;
    let mut avail = 0u64;
    for line in txt.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            if let Some(n) = rest.split_whitespace().next().and_then(|s| s.parse().ok()) {
                total = n;
            }
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            if let Some(n) = rest.split_whitespace().next().and_then(|s| s.parse().ok()) {
                avail = n;
            }
        }
    }
    (total, avail)
}

fn read_sys_uptime_secs() -> u64 {
    let Ok(txt) = fs::read_to_string("/proc/uptime") else {
        return 0;
    };
    txt.split_whitespace()
        .next()
        .and_then(|s| s.split('.').next())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

fn read_load_avg() -> String {
    let Ok(txt) = fs::read_to_string("/proc/loadavg") else {
        return String::new();
    };
    let parts: Vec<&str> = txt.split_whitespace().take(3).collect();
    parts.join(" ")
}

fn read_storage_mounts(root: &Path) -> Vec<MountStat> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = root;
        return Vec::new();
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(out) = std::process::Command::new("df").arg("-Pk").output() else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        let root_str = root.to_string_lossy();
        let root_prefix = if root_str == "/" {
            "/".to_string()
        } else {
            format!("{}/", root_str.trim_end_matches('/'))
        };
        let mut mounts = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 6 {
                continue;
            }
            let fs_name = cols[0];
            let Ok(total_kb) = cols[1].parse::<u64>() else {
                continue;
            };
            let Ok(used_kb) = cols[2].parse::<u64>() else {
                continue;
            };
            let Ok(avail_kb) = cols[3].parse::<u64>() else {
                continue;
            };
            let mp = cols[5..].join(" ");
            let is_relevant = mp == "/" || mp == root_str || mp.starts_with(&root_prefix);
            if !is_relevant || !seen.insert(mp.clone()) {
                continue;
            }
            // Skip tiny pseudo tmpfs container mount (e.g. 4MB /mnt wrapper) when not rootfs
            if mp != "/" && fs_name == "tmpfs" && total_kb <= 16384 {
                continue;
            }
            let total_bytes = total_kb.saturating_mul(1024);
            let used_bytes = used_kb.saturating_mul(1024);
            let avail_bytes = avail_kb.saturating_mul(1024);
            let used_pct = if total_kb > 0 {
                ((used_kb.saturating_mul(100) + total_kb / 2) / total_kb).min(100) as u32
            } else {
                0
            };
            mounts.push(MountStat {
                mount: mp,
                total_bytes,
                used_bytes,
                avail_bytes,
                used_pct,
            });
        }
        mounts.sort_by(|a, b| {
            let a_root = a.mount == "/";
            let b_root = b.mount == "/";
            a_root.cmp(&b_root).then_with(|| a.mount.cmp(&b.mount))
        });
        mounts
    }
}

fn handle_status(
    stream: &mut TcpStream,
    index: &Arc<FileIndex>,
    transcoder: &Arc<Transcoder>,
    active_conns: &AtomicUsize,
    bind_addr: &str,
    started_unix: u64,
    usb_io: &Mutex<Vec<UsbIoStat>>,
) {
    let syncing = index.syncing.load(Ordering::Relaxed);
    let (
        ready,
        dir_count,
        disk_count,
        total_files,
        total_dirs,
        total_size,
        root_hash,
        last_sync_unix,
        loaded_from_manifest,
    ) = if let Ok(d) = index.data.read() {
        let disks = d.dirs.values().filter(|n| n.is_mount).count();
        if let Some(root) = d.dirs.get("") {
            (
                true,
                d.dirs.len(),
                disks,
                root.total_files,
                root.total_dirs,
                root.total_size,
                root.tree_hash.clone(),
                d.last_sync_unix,
                d.loaded_from_manifest,
            )
        } else {
            (false, 0, disks, 0, 0, 0, String::new(), d.last_sync_unix, d.loaded_from_manifest)
        }
    } else {
        (false, 0, 0, 0, 0, 0, String::new(), 0, false)
    };

    let stats = index.last_stats.lock().map(|s| s.clone()).unwrap_or_default();
    let pregen = transcoder.idle_thumb_stats();
    let (active_streams, active_hls) = transcoder.active_playback_counts();
    let (sys_mem_total_kb, sys_mem_avail_kb) = read_sys_mem_kb();
    let process_rss_kb = read_process_rss_kb();
    let sys_uptime_secs = read_sys_uptime_secs();
    let service_uptime_secs = unix_now().saturating_sub(started_unix);
    let load_avg = read_load_avg();
    let cpu_cores = thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let mounts = read_storage_mounts(&index.root);

    let mut mounts_json = String::with_capacity(256);
    mounts_json.push('[');
    for (i, m) in mounts.iter().enumerate() {
        if i > 0 {
            mounts_json.push(',');
        }
        let _ = write!(
            mounts_json,
            "{{\"mount\":{},\"total_bytes\":{},\"used_bytes\":{},\"avail_bytes\":{},\"used_pct\":{}}}",
            json_string(&m.mount),
            m.total_bytes,
            m.used_bytes,
            m.avail_bytes,
            m.used_pct
        );
    }
    mounts_json.push(']');

    let usb_list = usb_io.lock().map(|g| g.clone()).unwrap_or_default();
    let mut usb_json = String::with_capacity(256);
    usb_json.push('[');
    for (i, u) in usb_list.iter().enumerate() {
        if i > 0 {
            usb_json.push(',');
        }
        let _ = write!(
            usb_json,
            "{{\"dev\":{},\"mount\":{},\"usb_speed_mbps\":{},\"max_bps\":{},\"read_bps\":{},\"write_bps\":{},\"bw_pct\":{},\"io_util_pct\":{}}}",
            json_string(&u.dev),
            json_string(&u.mount),
            u.usb_speed_mbps,
            u.max_bps,
            u.read_bps,
            u.write_bps,
            u.bw_pct,
            u.io_util_pct,
        );
    }
    usb_json.push(']');

    let mut out = String::with_capacity(1536);
    let _ = write!(
        out,
        "{{\"ok\":true,\"ready\":{},\"syncing\":{},\"root\":{},\"multi_disk\":{},\"disk_count\":{},\"transcode\":{},\"transcode_engine\":{},\"indexed_dirs\":{},\"total_files\":{},\"total_dirs\":{},\"total_size\":{},\"root_hash\":{},\"last_sync_unix\":{},\"loaded_from_manifest\":{},\"thumb_pregen\":{{\"enabled\":{},\"running\":{},\"completed\":{},\"cap_reached\":{},\"total\":{},\"cached\":{},\"generated\":{},\"failed\":{},\"cache_bytes\":{},\"max_bytes\":{}}},\"last_sync\":{{\"mode\":{},\"scope\":{},\"scanned_dirs\":{},\"skipped_dirs\":{},\"changed_dirs\":{},\"elapsed_ms\":{},\"manifest_written\":{},\"finished_unix\":{}}},\"router\":{{\"version\":{},\"pid\":{},\"bind\":{},\"service_uptime_secs\":{},\"sys_uptime_secs\":{},\"cpu_cores\":{},\"load_avg\":{},\"process_rss_kb\":{},\"sys_mem_total_kb\":{},\"sys_mem_avail_kb\":{},\"active_conns\":{},\"active_streams\":{},\"active_hls\":{},\"hw_vaapi\":{},\"mounts\":{},\"usb_io\":{}}}}}",
        ready,
        syncing,
        json_string(&index.root.to_string_lossy()),
        index.is_multi_disk_container(),
        disk_count,
        transcoder.can_transcode(),
        json_string(transcoder.engine_name()),
        dir_count,
        total_files,
        total_dirs,
        total_size,
        json_string(&root_hash),
        last_sync_unix,
        loaded_from_manifest,
        pregen.enabled,
        pregen.running,
        pregen.completed,
        pregen.cap_reached,
        pregen.total_videos,
        pregen.cached_videos,
        pregen.generated_session,
        pregen.failed_videos,
        pregen.cache_bytes,
        pregen.max_bytes,
        json_string(&stats.mode),
        json_string(&stats.scope),
        stats.scanned_dirs,
        stats.skipped_dirs,
        stats.changed_dirs,
        stats.elapsed_ms,
        stats.manifest_written,
        stats.finished_unix,
        json_string(env!("CARGO_PKG_VERSION")),
        std::process::id(),
        json_string(bind_addr),
        service_uptime_secs,
        sys_uptime_secs,
        cpu_cores,
        json_string(&load_avg),
        process_rss_kb,
        sys_mem_total_kb,
        sys_mem_avail_kb,
        active_conns.load(Ordering::Relaxed),
        active_streams,
        active_hls,
        transcoder.hw_vaapi,
        mounts_json,
        usb_json,
    );
    write_response(
        stream,
        200,
        "application/json; charset=utf-8",
        out.as_bytes(),
        &[
            ("Cache-Control", "no-store"),
            ("Access-Control-Allow-Origin", "*"),
        ],
    );
}

fn handle_list(stream: &mut TcpStream, index: &Arc<FileIndex>, query: &HashMap<String, String>) {
    let raw_path = query.get("path").map(|s| s.as_str()).unwrap_or("");
    let rel = match sanitize_rel_path(raw_path) {
        Ok(p) => p,
        Err(e) => return write_json_err(stream, 400, &e),
    };

    let guard = match index.data.read() {
        Ok(g) => g,
        Err(_) => return write_json_err(stream, 500, "index lock error"),
    };
    let node = match guard.dirs.get(&rel) {
        Some(n) => n,
        None => {
            if guard.dirs.is_empty() {
                return write_json(
                    stream,
                    200,
                    "{\"ok\":true,\"ready\":false,\"syncing\":true,\"items\":[]}",
                );
            }
            return write_json_err(stream, 404, "directory not in index");
        }
    };

    let mut out = String::with_capacity(4096);
    let _ = write!(
        out,
        "{{\"ok\":true,\"ready\":true,\"syncing\":{},\"multi_disk_root\":{},\"path\":{},\"parent\":{},\"name\":{},\"is_mount\":{},\"fs_type\":{},\"dir_mtime_ms\":{},\"direct_hash\":{},\"tree_hash\":{},\"direct_files\":{},\"direct_dirs\":{},\"direct_size\":{},\"total_files\":{},\"total_dirs\":{},\"total_size\":{},\"subdirs\":[",
        index.syncing.load(Ordering::Relaxed),
        index.is_multi_disk_container() && node.rel_path.is_empty(),
        json_string(&node.rel_path),
        json_string(&parent_rel(&node.rel_path)),
        json_string(&node.name),
        node.is_mount,
        json_string(&node.fs_type),
        node.dir_mtime_ms,
        json_string(&node.direct_hash),
        json_string(&node.tree_hash),
        node.direct_files,
        node.direct_dirs,
        node.direct_size,
        node.total_files,
        node.total_dirs,
        node.total_size,
    );

    let mut first = true;
    for sub_rel in &node.subdirs {
        if let Some(sub) = guard.dirs.get(sub_rel) {
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str("{\"is_dir\":true,\"is_mount\":");
            out.push_str(if sub.is_mount { "true" } else { "false" });
            out.push_str(",\"fs_type\":");
            escape_json_str(&sub.fs_type, &mut out);
            out.push_str(",\"fs_device\":");
            escape_json_str(&sub.fs_device, &mut out);
            out.push_str(",\"name\":");
            escape_json_str(&sub.name, &mut out);
            out.push_str(",\"path\":");
            escape_json_str(&sub.rel_path, &mut out);
            let _ = write!(
                out,
                ",\"size\":{},\"direct_size\":{},\"total_files\":{},\"total_dirs\":{},\"direct_files\":{},\"direct_dirs\":{},\"mtime_ms\":{},\"tree_hash\":{},\"direct_hash\":{}}}",
                sub.total_size,
                sub.direct_size,
                sub.total_files,
                sub.total_dirs,
                sub.direct_files,
                sub.direct_dirs,
                sub.dir_mtime_ms,
                json_string(&sub.tree_hash),
                json_string(&sub.direct_hash),
            );
        }
    }

    out.push_str("],\"files\":[");
    first = true;
    for f in &node.files {
        if !first {
            out.push(',');
        }
        first = false;
        let full_rel = if node.rel_path.is_empty() {
            f.name.clone()
        } else {
            format!("{}/{}", node.rel_path, f.name)
        };
        out.push_str("{\"is_dir\":false,\"name\":");
        escape_json_str(&f.name, &mut out);
        out.push_str(",\"path\":");
        escape_json_str(&full_rel, &mut out);
        let _ = write!(
            out,
            ",\"size\":{},\"mtime_ms\":{},\"kind\":{}}}",
            f.size,
            f.mtime_ms,
            json_string(file_kind(&f.name)),
        );
    }
    out.push_str("]}");
    write_json(stream, 200, &out);
}

fn handle_search(stream: &mut TcpStream, index: &Arc<FileIndex>, query: &HashMap<String, String>) {
    let q = query.get("q").map(|s| s.as_str()).unwrap_or("");
    let kind = query.get("kind").map(|s| s.as_str()).unwrap_or("all");
    let scope = query.get("path").map(|s| s.as_str()).unwrap_or("");
    let limit: usize = query
        .get("limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(200)
        .min(1000);

    let hits = match index.search(q, kind, scope, limit) {
        Ok(h) => h,
        Err(e) => return write_json_err(stream, 400, &e),
    };

    let mut out = String::with_capacity(2048);
    let _ = write!(
        out,
        "{{\"ok\":true,\"query\":{},\"count\":{},\"hits\":[",
        json_string(q),
        hits.len()
    );
    for (i, h) in hits.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"is_dir\":");
        out.push_str(if h.is_dir { "true" } else { "false" });
        out.push_str(",\"is_mount\":");
        out.push_str(if h.is_mount { "true" } else { "false" });
        out.push_str(",\"fs_type\":");
        escape_json_str(&h.fs_type, &mut out);
        out.push_str(",\"name\":");
        escape_json_str(&h.name, &mut out);
        out.push_str(",\"path\":");
        escape_json_str(&h.rel_path, &mut out);
        out.push_str(",\"parent\":");
        escape_json_str(&h.parent_path, &mut out);
        let _ = write!(
            out,
            ",\"size\":{},\"mtime_ms\":{},\"total_files\":{},\"total_dirs\":{},\"tree_hash\":{},\"kind\":{}}}",
            h.size,
            h.mtime_ms,
            h.total_files,
            h.total_dirs,
            json_string(&h.tree_hash),
            json_string(if h.is_dir { "dir" } else { file_kind(&h.name) }),
        );
    }
    out.push_str("]}");
    write_json(stream, 200, &out);
}

fn handle_sync(stream: &mut TcpStream, index: &Arc<FileIndex>, body: &[u8]) {
    let body_str = std::str::from_utf8(body).unwrap_or("");
    let (mode, scope, async_run) = if let Ok(v) = parse_json(body_str) {
        (
            v.get_str("mode").unwrap_or("fast").to_string(),
            v.get_str("path").unwrap_or("").to_string(),
            v.get_str("async").map(|s| s == "1").unwrap_or(false),
        )
    } else {
        ("fast".to_string(), String::new(), false)
    };
    let deep = mode == "deep";

    if async_run {
        let idx = Arc::clone(index);
        thread::spawn(move || {
            let _ = idx.sync_incremental(deep, &scope);
        });
        return write_json(stream, 202, "{\"ok\":true,\"started\":true}");
    }

    match index.sync_incremental(deep, &scope) {
        Ok(st) => {
            let mut out = String::with_capacity(256);
            let _ = write!(
                out,
                "{{\"ok\":true,\"mode\":{},\"scope\":{},\"scanned_dirs\":{},\"skipped_dirs\":{},\"changed_dirs\":{},\"elapsed_ms\":{},\"manifest_written\":{}}}",
                json_string(&st.mode),
                json_string(&st.scope),
                st.scanned_dirs,
                st.skipped_dirs,
                st.changed_dirs,
                st.elapsed_ms,
                st.manifest_written,
            );
            write_json(stream, 200, &out);
        }
        Err(e) => write_json_err(stream, 409, &e),
    }
}

fn handle_mkdir(stream: &mut TcpStream, index: &Arc<FileIndex>, body: &[u8]) {
    let body_str = std::str::from_utf8(body).unwrap_or("");
    let val = match parse_json(body_str) {
        Ok(v) => v,
        Err(e) => return write_json_err(stream, 400, &e),
    };
    let parent = val.get_str("parent").unwrap_or("");
    let clean_parent_check = sanitize_rel_path(parent).unwrap_or_default();
    if index.is_multi_disk_container() && clean_parent_check.is_empty() {
        return write_json_err(stream, 400, "please open a disk before creating a folder");
    }
    let name = match val.get_str("name") {
        Some(n) => n.trim(),
        None => return write_json_err(stream, 400, "missing name"),
    };
    let (target_rel, target_abs) = match index.resolve_new_child_safe(parent, name) {
        Ok(x) => x,
        Err(e) => return write_json_err(stream, 400, &e),
    };
    if target_abs.exists() {
        return write_json_err(stream, 409, "target already exists");
    }
    if let Err(e) = fs::create_dir(&target_abs) {
        return write_json_err(stream, 500, &format!("mkdir failed: {}", e));
    }
    let clean_parent = parent_rel(&target_rel);
    index.refresh_paths_after_mutation(&[clean_parent]);
    let out = format!("{{\"ok\":true,\"path\":{}}}", json_string(&target_rel));
    write_json(stream, 200, &out);
}

fn handle_rename(stream: &mut TcpStream, index: &Arc<FileIndex>, body: &[u8]) {
    let body_str = std::str::from_utf8(body).unwrap_or("");
    let val = match parse_json(body_str) {
        Ok(v) => v,
        Err(e) => return write_json_err(stream, 400, &e),
    };
    let src_raw = match val.get_str("path") {
        Some(p) => p,
        None => return write_json_err(stream, 400, "missing path"),
    };
    let new_name = match val.get_str("new_name") {
        Some(n) => n.trim(),
        None => return write_json_err(stream, 400, "missing new_name"),
    };
    if let Err(e) = validate_single_name(new_name) {
        return write_json_err(stream, 400, &e);
    }
    let (src_rel, src_abs) = match index.resolve_existing_safe(src_raw) {
        Ok(x) => x,
        Err(e) => return write_json_err(stream, 400, &e),
    };
    if index.is_protected_mount(&src_rel, &src_abs) {
        return write_json_err(stream, 400, "cannot rename a mounted disk root");
    }
    let parent = parent_rel(&src_rel);
    let (dst_rel, dst_abs) = match index.resolve_new_child_safe(&parent, new_name) {
        Ok(x) => x,
        Err(e) => return write_json_err(stream, 400, &e),
    };
    if dst_abs.exists() {
        return write_json_err(stream, 409, "destination name already exists");
    }
    if let Err(e) = fs::rename(&src_abs, &dst_abs) {
        return write_json_err(stream, 500, &format!("rename failed: {}", e));
    }
    index.refresh_paths_after_mutation(&[parent]);
    let out = format!("{{\"ok\":true,\"path\":{}}}", json_string(&dst_rel));
    write_json(stream, 200, &out);
}

fn handle_move(stream: &mut TcpStream, index: &Arc<FileIndex>, body: &[u8]) {
    let body_str = std::str::from_utf8(body).unwrap_or("");
    let val = match parse_json(body_str) {
        Ok(v) => v,
        Err(e) => return write_json_err(stream, 400, &e),
    };
    let src_raw = match val.get_str("src") {
        Some(p) => p,
        None => return write_json_err(stream, 400, "missing src"),
    };
    let dst_dir_raw = val.get_str("dst_dir").unwrap_or("");

    let (src_rel, src_abs) = match index.resolve_existing_safe(src_raw) {
        Ok(x) => x,
        Err(e) => return write_json_err(stream, 400, &e),
    };
    if index.is_protected_mount(&src_rel, &src_abs) {
        return write_json_err(stream, 400, "cannot move a mounted disk root");
    }
    let (dst_dir_rel, dst_dir_abs) = match index.resolve_existing_safe(dst_dir_raw) {
        Ok(x) => x,
        Err(e) => return write_json_err(stream, 400, &e),
    };
    if index.is_multi_disk_container() && dst_dir_rel.is_empty() {
        return write_json_err(stream, 400, "cannot move directly into /mnt root; choose a disk folder");
    }
    if !dst_dir_abs.is_dir() {
        return write_json_err(stream, 400, "destination is not a directory");
    }
    if src_abs.is_dir()
        && (dst_dir_rel == src_rel || dst_dir_rel.starts_with(&format!("{}/", src_rel)))
    {
        return write_json_err(stream, 400, "cannot move folder into itself");
    }

    let item_name = dir_display_name(&src_rel);
    let (dst_rel, dst_abs) = match index.resolve_new_child_safe(&dst_dir_rel, &item_name) {
        Ok(x) => x,
        Err(e) => return write_json_err(stream, 400, &e),
    };
    if dst_abs.exists() {
        return write_json_err(stream, 409, "target already exists in destination");
    }
    if let Err(e) = move_path_any_fs(&src_abs, &dst_abs) {
        return write_json_err(stream, 500, &e);
    }

    let old_parent = parent_rel(&src_rel);
    index.refresh_paths_after_mutation(&[old_parent, dst_dir_rel]);
    let out = format!("{{\"ok\":true,\"path\":{}}}", json_string(&dst_rel));
    write_json(stream, 200, &out);
}

fn handle_delete(stream: &mut TcpStream, index: &Arc<FileIndex>, body: &[u8]) {
    let body_str = std::str::from_utf8(body).unwrap_or("");
    let val = match parse_json(body_str) {
        Ok(v) => v,
        Err(e) => return write_json_err(stream, 400, &e),
    };
    let path_raw = match val.get_str("path") {
        Some(p) => p,
        None => return write_json_err(stream, 400, "missing path"),
    };
    let (rel, abs) = match index.resolve_existing_safe(path_raw) {
        Ok(x) => x,
        Err(e) => return write_json_err(stream, 400, &e),
    };
    if index.is_protected_mount(&rel, &abs) {
        return write_json_err(stream, 400, "cannot delete a mounted disk root");
    }
    let res = if abs.is_dir() {
        fs::remove_dir_all(&abs)
    } else {
        fs::remove_file(&abs)
    };
    if let Err(e) = res {
        return write_json_err(stream, 500, &format!("delete failed: {}", e));
    }
    let parent = parent_rel(&rel);
    index.refresh_paths_after_mutation(&[parent]);
    write_json(stream, 200, "{\"ok\":true}");
}

fn serve_file_range(
    stream: &mut TcpStream,
    abs: &Path,
    headers: &HashMap<String, String>,
    head_only: bool,
    download: bool,
) {
    if !abs.is_file() {
        return write_json_err(stream, 400, "not a file");
    }
    let mut file = match File::open(abs) {
        Ok(f) => f,
        Err(e) => return write_json_err(stream, 500, &e.to_string()),
    };
    let total_len = match file.metadata() {
        Ok(m) => m.len(),
        Err(e) => return write_json_err(stream, 500, &e.to_string()),
    };

    let _ = stream.set_write_timeout(Some(Duration::from_secs(300)));
    let mime = mime_for_path(abs);
    let filename = abs
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let disp_type = if download { "attachment" } else { "inline" };
    let disp_val = format!(
        "{}; filename*=UTF-8''{}",
        disp_type,
        percent_encode_uri(&filename)
    );

    let (status_line, start, end) = if let Some(rng) = headers.get("range") {
        match parse_range(rng, total_len) {
            Some((s, e)) => ("HTTP/1.1 206 Partial Content", s, e),
            None => {
                let hdr = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                    total_len
                );
                let _ = stream.write_all(hdr.as_bytes());
                return;
            }
        }
    } else if total_len == 0 {
        ("HTTP/1.1 200 OK", 0, 0)
    } else {
        ("HTTP/1.1 200 OK", 0, total_len - 1)
    };

    let content_len = if total_len == 0 { 0 } else { end - start + 1 };
    let mut hdr = String::with_capacity(256);
    let _ = write!(
        hdr,
        "{}\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nContent-Disposition: {}\r\nConnection: close\r\n",
        status_line, mime, content_len, disp_val
    );
    if status_line.starts_with("HTTP/1.1 206") {
        let _ = write!(hdr, "Content-Range: bytes {}-{}/{}\r\n", start, end, total_len);
    }
    hdr.push_str("\r\n");

    if stream.write_all(hdr.as_bytes()).is_err() || head_only || content_len == 0 {
        return;
    }

    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return;
    }
    let mut buf = [0u8; 65536];
    let mut remaining = content_len;
    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        match file.read(&mut buf[..to_read]) {
            Ok(0) => break,
            Ok(n) => {
                if stream.write_all(&buf[..n]).is_err() {
                    break;
                }
                remaining -= n as u64;
            }
            Err(_) => break,
        }
    }
}

fn handle_raw(
    stream: &mut TcpStream,
    index: &Arc<FileIndex>,
    query: &HashMap<String, String>,
    headers: &HashMap<String, String>,
    head_only: bool,
) {
    let raw_path = match query.get("path") {
        Some(p) => p,
        None => return write_json_err(stream, 400, "missing path"),
    };
    let download = query.get("download").map(|s| s == "1").unwrap_or(false);
    let (_rel, abs) = match index.resolve_existing_safe(raw_path) {
        Ok(x) => x,
        Err(e) => return write_json_err(stream, 404, &e),
    };
    serve_file_range(stream, &abs, headers, head_only, download);
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn dav_href(rel: &str, is_dir: bool) -> String {
    if rel.is_empty() {
        return "/dav/".to_string();
    }
    let mut out = String::with_capacity(rel.len() + 16);
    out.push_str("/dav/");
    for (i, seg) in rel.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        out.push_str(&percent_encode_uri(seg));
    }
    if is_dir {
        out.push('/');
    }
    out
}

fn format_http_date(mtime_ms: i64) -> String {
    let secs = (mtime_ms / 1000).max(0);
    let days = secs / 86400;
    let rem = secs % 86400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let dow = ((days + 4) % 7) as usize; // 1970-01-01 was Thursday (4)
    let wdays = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    // Civil date from days since 1970-01-01 (Howard Hinnant algorithm)
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        wdays[dow],
        d,
        months[(m - 1) as usize],
        year,
        hour,
        min,
        sec
    )
}

fn push_dav_dir_response(xml: &mut String, rel: &str, name: &str, mtime_ms: i64) {
    let href = dav_href(rel, true);
    let disp = if name.is_empty() { "dav" } else { name };
    let _ = write!(
        xml,
        "<D:response><D:href>{}</D:href><D:propstat><D:prop><D:displayname>{}</D:displayname><D:resourcetype><D:collection/></D:resourcetype><D:getlastmodified>{}</D:getlastmodified></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
        escape_xml(&href),
        escape_xml(disp),
        format_http_date(mtime_ms),
    );
}

fn push_dav_file_response(xml: &mut String, rel: &str, name: &str, size: u64, mtime_ms: i64) {
    let href = dav_href(rel, false);
    let mime = mime_for_path(Path::new(name));
    let etag = format!("\"{:x}-{:x}\"", size, mtime_ms.max(0));
    let _ = write!(
        xml,
        "<D:response><D:href>{}</D:href><D:propstat><D:prop><D:displayname>{}</D:displayname><D:resourcetype/><D:getcontentlength>{}</D:getcontentlength><D:getcontenttype>{}</D:getcontenttype><D:getlastmodified>{}</D:getlastmodified><D:getetag>{}</D:getetag></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
        escape_xml(&href),
        escape_xml(name),
        size,
        escape_xml(mime),
        format_http_date(mtime_ms),
        escape_xml(&etag),
    );
}

fn handle_webdav(stream: &mut TcpStream, index: &Arc<FileIndex>, req: &HttpRequest) {
    let sub_raw = req
        .path
        .strip_prefix("/dav")
        .unwrap_or("")
        .trim_matches('/');
    let rel = match sanitize_rel_path(sub_raw) {
        Ok(p) => p,
        Err(_) => return write_response(stream, 400, "text/plain; charset=utf-8", b"Bad Path", &[]),
    };

    match req.method.as_str() {
        "OPTIONS" => {
            write_response(
                stream,
                200,
                "text/plain; charset=utf-8",
                b"",
                &[
                    ("DAV", "1"),
                    ("Allow", "OPTIONS, GET, HEAD, PROPFIND"),
                    ("MS-Author-Via", "DAV"),
                ],
            );
        }
        "PROPFIND" => {
            let depth = req
                .headers
                .get("depth")
                .map(|s| s.trim())
                .unwrap_or("1");
            let guard = match index.data.read() {
                Ok(g) => g,
                Err(_) => {
                    return write_response(
                        stream,
                        500,
                        "text/plain; charset=utf-8",
                        b"Index Locked",
                        &[],
                    )
                }
            };
            let mut xml = String::with_capacity(2048);
            xml.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\">");
            if let Some(dir) = guard.dirs.get(&rel) {
                push_dav_dir_response(&mut xml, &dir.rel_path, &dir.name, dir.dir_mtime_ms);
                if depth != "0" {
                    for sub_rel in &dir.subdirs {
                        if let Some(sub) = guard.dirs.get(sub_rel) {
                            push_dav_dir_response(
                                &mut xml,
                                &sub.rel_path,
                                &sub.name,
                                sub.dir_mtime_ms,
                            );
                        }
                    }
                    for f in &dir.files {
                        let f_rel = if dir.rel_path.is_empty() {
                            f.name.clone()
                        } else {
                            format!("{}/{}", dir.rel_path, f.name)
                        };
                        push_dav_file_response(&mut xml, &f_rel, &f.name, f.size, f.mtime_ms);
                    }
                }
                xml.push_str("</D:multistatus>");
                write_response(
                    stream,
                    207,
                    "application/xml; charset=utf-8",
                    xml.as_bytes(),
                    &[("DAV", "1")],
                );
            } else if !rel.is_empty() {
                let parent = parent_rel(&rel);
                let fname = rel.rsplit('/').next().unwrap_or("");
                if let Some(pdir) = guard.dirs.get(&parent) {
                    if let Some(f) = pdir.files.iter().find(|x| x.name == fname) {
                        push_dav_file_response(&mut xml, &rel, &f.name, f.size, f.mtime_ms);
                        xml.push_str("</D:multistatus>");
                        return write_response(
                            stream,
                            207,
                            "application/xml; charset=utf-8",
                            xml.as_bytes(),
                            &[("DAV", "1")],
                        );
                    }
                }
                write_response(stream, 404, "text/plain; charset=utf-8", b"Not Found", &[]);
            } else {
                write_response(stream, 404, "text/plain; charset=utf-8", b"Not Found", &[]);
            }
        }
        "GET" | "HEAD" => {
            let head_only = req.method == "HEAD";
            if let Ok((_r, abs)) = index.resolve_existing_safe(&rel) {
                if abs.is_file() {
                    return serve_file_range(stream, &abs, &req.headers, head_only, false);
                }
                if abs.is_dir() {
                    let mut html = String::with_capacity(1024);
                    let _ = write!(
                        html,
                        "<!doctype html><meta charset=\"utf-8\"><title>Index of /dav/{}</title><h1>Index of /dav/{}</h1><ul>",
                        escape_xml(&rel),
                        escape_xml(&rel)
                    );
                    if !rel.is_empty() {
                        let parent = parent_rel(&rel);
                        let _ = write!(html, "<li><a href=\"{}\">../</a></li>", escape_xml(&dav_href(&parent, true)));
                    }
                    if let Ok(guard) = index.data.read() {
                        if let Some(dir) = guard.dirs.get(&rel) {
                            for sub_rel in &dir.subdirs {
                                if let Some(sub) = guard.dirs.get(sub_rel) {
                                    let _ = write!(
                                        html,
                                        "<li><a href=\"{}\">{}/</a></li>",
                                        escape_xml(&dav_href(&sub.rel_path, true)),
                                        escape_xml(&sub.name)
                                    );
                                }
                            }
                            for f in &dir.files {
                                let f_rel = if dir.rel_path.is_empty() {
                                    f.name.clone()
                                } else {
                                    format!("{}/{}", dir.rel_path, f.name)
                                };
                                let _ = write!(
                                    html,
                                    "<li><a href=\"{}\">{}</a></li>",
                                    escape_xml(&dav_href(&f_rel, false)),
                                    escape_xml(&f.name)
                                );
                            }
                        }
                    }
                    html.push_str("</ul>");
                    return write_response(
                        stream,
                        200,
                        "text/html; charset=utf-8",
                        if head_only { b"" } else { html.as_bytes() },
                        &[("DAV", "1")],
                    );
                }
            }
            write_response(stream, 404, "text/plain; charset=utf-8", b"Not Found", &[]);
        }
        _ => {
            write_response(
                stream,
                405,
                "text/plain; charset=utf-8",
                b"Method Not Allowed",
                &[("Allow", "OPTIONS, GET, HEAD, PROPFIND")],
            );
        }
    }
}

fn handle_video_info(
    stream: &mut TcpStream,
    index: &Arc<FileIndex>,
    transcoder: &Arc<Transcoder>,
    query: &HashMap<String, String>,
) {
    let raw_path = match query.get("path") {
        Some(p) => p,
        None => return write_json_err(stream, 400, "missing path"),
    };
    let (rel, abs) = match index.resolve_existing_safe(raw_path) {
        Ok(x) => x,
        Err(e) => return write_json_err(stream, 404, &e),
    };
    if !abs.is_file() {
        return write_json_err(stream, 400, "not a file");
    }
    let meta = transcoder.probe(&rel, &abs);
    let is_4k = is_4k_resolution(meta.width, meta.height);
    let ext = abs
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let needs_hw_container = matches!(
        ext.as_str(),
        "hevc" | "h265" | "265" | "h264" | "264" | "avi" | "wmv" | "flv" | "f4v" | "rmvb" | "rm"
            | "vob" | "ts" | "m2ts" | "mts" | "mpg" | "mpeg"
    );
    let default_mode = if (is_4k || needs_hw_container) && transcoder.can_transcode() {
        "hw"
    } else {
        "direct"
    };
    let default_q = if default_mode == "hw" {
        "1080p"
    } else {
        "original"
    };
    let mut out = String::with_capacity(448);
    let _ = write!(
        out,
        "{{\"ok\":true,\"transcode\":{},\"can_remux\":{},\"engine\":{},\"is_4k\":{},\"default_mode\":{},\"default_quality\":{},\"duration\":{:.3},\"bitrate\":{},\"width\":{},\"height\":{},\"video_codec\":{},\"audio_codec\":{},\"pix_fmt\":{}}}",
        transcoder.can_transcode(),
        transcoder.can_remux(),
        json_string(transcoder.engine_name()),
        is_4k,
        json_string(default_mode),
        json_string(default_q),
        meta.duration,
        meta.bitrate,
        meta.width,
        meta.height,
        json_string(&meta.video_codec),
        json_string(&meta.audio_codec),
        json_string(&meta.pix_fmt),
    );
    write_json(stream, 200, &out);
}

fn handle_video_thumb(
    stream: &mut TcpStream,
    index: &Arc<FileIndex>,
    transcoder: &Arc<Transcoder>,
    query: &HashMap<String, String>,
) {
    let raw_path = match query.get("path") {
        Some(p) => p,
        None => return write_json_err(stream, 400, "missing path"),
    };
    let clean_rel = match sanitize_rel_path(raw_path) {
        Ok(p) if !p.is_empty() => p,
        Ok(_) => return write_json_err(stream, 400, "invalid path"),
        Err(e) => return write_json_err(stream, 400, &e),
    };
    // Zero-HDD fast path: check in-memory index + router SSD cache before touching data disk
    if let Some((size, mtime_ms)) = index.lookup_file_meta(&clean_rel) {
        if let Some(jpg) = transcoder.read_cached_thumb(&clean_rel, size, mtime_ms) {
            write_response(
                stream,
                200,
                "image/jpeg",
                &jpg,
                &[("Cache-Control", "public, max-age=31536000, immutable")],
            );
            return;
        }
    }
    let (rel, abs) = match index.resolve_existing_safe(&clean_rel) {
        Ok(x) => x,
        Err(e) => return write_json_err(stream, 404, &e),
    };
    if !abs.is_file() {
        return write_json_err(stream, 400, "not a file");
    }
    match transcoder.get_or_create_thumb(&rel, &abs) {
        Ok(jpg) => write_response(
            stream,
            200,
            "image/jpeg",
            &jpg,
            &[("Cache-Control", "public, max-age=31536000, immutable")],
        ),
        Err(e) => write_json_err(stream, 503, &e),
    }
}

fn handle_video_frame(
    stream: &mut TcpStream,
    index: &Arc<FileIndex>,
    transcoder: &Arc<Transcoder>,
    query: &HashMap<String, String>,
) {
    let raw_path = match query.get("path") {
        Some(p) => p,
        None => return write_json_err(stream, 400, "missing path"),
    };
    let sec: u64 = query
        .get("t")
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v.floor() as u64)
        .unwrap_or(0);
    let width: u32 = query
        .get("w")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(240);

    let (rel, abs) = match index.resolve_existing_safe(raw_path) {
        Ok(x) => x,
        Err(e) => return write_json_err(stream, 404, &e),
    };
    if !abs.is_file() {
        return write_json_err(stream, 400, "not a file");
    }
    match transcoder.extract_seek_frame(&rel, &abs, sec, width) {
        Ok(jpg) => write_response(
            stream,
            200,
            "image/jpeg",
            &jpg,
            &[("Cache-Control", "private, max-age=600")],
        ),
        Err(e) => write_json_err(stream, 503, &e),
    }
}

fn handle_video_stream(
    stream: &mut TcpStream,
    index: &Arc<FileIndex>,
    transcoder: &Arc<Transcoder>,
    query: &HashMap<String, String>,
) {
    let raw_path = match query.get("path") {
        Some(p) => p,
        None => return write_json_err(stream, 400, "missing path"),
    };
    let q_str = query.get("q").map(|s| s.as_str()).unwrap_or("1080p");
    let quality = match Quality::parse(q_str) {
        Some(q) => q,
        None => return write_json_err(stream, 400, "invalid quality (use 1080p, 720p, 480p, remux)"),
    };
    let start_sec: f64 = query
        .get("t")
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0);
    let sid = query.get("sid").map(|s| s.as_str()).unwrap_or("");

    let (rel, abs) = match index.resolve_existing_safe(raw_path) {
        Ok(x) => x,
        Err(e) => return write_json_err(stream, 404, &e),
    };
    if !abs.is_file() {
        return write_json_err(stream, 400, "not a file");
    }

    let (mut child, mut engine) =
        match transcoder.spawn_fmp4_stream(&rel, &abs, quality, start_sec, sid, false) {
            Ok(x) => x,
            Err(e) => return write_json_err(stream, 503, &e),
        };
    let mut pid = child.id();
    let mut stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            transcoder.finish_stream(sid, pid);
            return write_json_err(stream, 500, "failed to attach ffmpeg stdout");
        }
    };

    let mut buf = [0u8; 32768];
    let mut first_n = stdout.read(&mut buf).unwrap_or(0);
    // If full VA-API hwdec exited with 0 bytes on a tricky file/seek point,
    // automatically retry once with CPU decode + VA-API hardware encode before sending headers.
    if first_n == 0 && engine == "vaapi" && quality != Quality::Remux {
        let _ = child.kill();
        let _ = child.wait();
        transcoder.finish_stream(sid, pid);
        if let Ok((mut retry_child, retry_eng)) =
            transcoder.spawn_fmp4_stream(&rel, &abs, quality, start_sec, sid, true)
        {
            let retry_pid = retry_child.id();
            if let Some(mut retry_out) = retry_child.stdout.take() {
                first_n = retry_out.read(&mut buf).unwrap_or(0);
                child = retry_child;
                pid = retry_pid;
                engine = retry_eng;
                stdout = retry_out;
            } else {
                let _ = retry_child.kill();
                let _ = retry_child.wait();
                transcoder.finish_stream(sid, retry_pid);
            }
        }
    }

    if first_n == 0 {
        let _ = child.kill();
        let _ = child.wait();
        transcoder.finish_stream(sid, pid);
        return write_json_err(stream, 502, "transcoder produced no output");
    }

    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let hdr = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nCache-Control: no-store\r\nX-Transcode-Engine: {}\r\nConnection: close\r\n\r\n",
        engine
    );
    if stream.write_all(hdr.as_bytes()).is_err() || stream.write_all(&buf[..first_n]).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        transcoder.finish_stream(sid, pid);
        return;
    }

    loop {
        match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if stream.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    let _ = child.kill();
    let _ = child.wait();
    transcoder.finish_stream(sid, pid);
}

fn handle_video_hls_start(
    stream: &mut TcpStream,
    index: &Arc<FileIndex>,
    transcoder: &Arc<Transcoder>,
    body: &[u8],
) {
    let body_str = std::str::from_utf8(body).unwrap_or("");
    let val = match parse_json(body_str) {
        Ok(v) => v,
        Err(e) => return write_json_err(stream, 400, &e),
    };
    let raw_path = match val.get_str("path") {
        Some(p) => p,
        None => return write_json_err(stream, 400, "missing path"),
    };
    let q_str = val.get_str("q").unwrap_or("1080p");
    let quality = match Quality::parse(q_str) {
        Some(q) => q,
        None => return write_json_err(stream, 400, "invalid quality"),
    };
    let start_sec: f64 = val
        .get_str("t")
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0);
    let sid = val.get_str("sid").unwrap_or("");

    let (rel, abs) = match index.resolve_existing_safe(raw_path) {
        Ok(x) => x,
        Err(e) => return write_json_err(stream, 404, &e),
    };
    if !abs.is_file() {
        return write_json_err(stream, 400, "not a file");
    }

    match transcoder.start_hls(&rel, &abs, quality, start_sec, sid) {
        Ok((id, engine)) => {
            let url = format!("/api/video/hls/{}/index.m3u8", id);
            let out = format!(
                "{{\"ok\":true,\"id\":{},\"url\":{},\"engine\":{}}}",
                json_string(&id),
                json_string(&url),
                json_string(&engine)
            );
            write_json(stream, 200, &out);
        }
        Err(e) => write_json_err(stream, 503, &e),
    }
}

fn handle_video_hls_stop(
    stream: &mut TcpStream,
    transcoder: &Arc<Transcoder>,
    body: &[u8],
) {
    let body_str = std::str::from_utf8(body).unwrap_or("");
    if let Ok(val) = parse_json(body_str) {
        if let Some(id) = val.get_str("id") {
            transcoder.stop_hls_by_id(id);
        }
        if let Some(sid) = val.get_str("sid") {
            transcoder.stop_hls_by_sid(sid);
            transcoder.kill_stream_by_sid(sid);
        }
    }
    write_json(stream, 200, "{\"ok\":true}");
}

fn handle_video_hls_file(
    stream: &mut TcpStream,
    transcoder: &Arc<Transcoder>,
    rest: &str,
    head_only: bool,
) {
    let Some((id, filename)) = rest.split_once('/') else {
        return write_json_err(stream, 404, "invalid hls path");
    };
    let Some(file_path) = transcoder.resolve_hls_file(id, filename) else {
        return write_json_err(stream, 404, "hls segment not found");
    };
    let data = match fs::read(&file_path) {
        Ok(d) => d,
        Err(_) => return write_json_err(stream, 404, "failed to read hls file"),
    };
    let (ctype, cache) = if filename.ends_with(".m3u8") {
        ("application/vnd.apple.mpegurl", "no-store")
    } else {
        ("video/mp2t", "private, max-age=60")
    };
    if head_only {
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: {}\r\nConnection: close\r\n\r\n",
            ctype,
            data.len(),
            cache
        );
        let _ = stream.write_all(hdr.as_bytes());
    } else {
        write_response(stream, 200, ctype, &data, &[("Cache-Control", cache)]);
    }
}

fn parse_range(header: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let spec = header.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (s_str, e_str) = first.split_once('-')?;
    if s_str.is_empty() {
        let suffix: u64 = e_str.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        Some((start, total - 1))
    } else {
        let start: u64 = s_str.parse().ok()?;
        if start >= total {
            return None;
        }
        let end = if e_str.is_empty() {
            total - 1
        } else {
            e_str.parse::<u64>().ok()?.min(total - 1)
        };
        if end < start {
            return None;
        }
        Some((start, end))
    }
}

fn read_request(stream: &mut TcpStream) -> Result<HttpRequest, ()> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|_| ())?);
    let mut first_line = String::new();
    if reader.read_line(&mut first_line).map_err(|_| ())? == 0 {
        return Err(());
    }
    let mut parts = first_line.trim().split_whitespace();
    let method = parts.next().ok_or(())?.to_string();
    let target = parts.next().ok_or(())?;
    let (raw_path, raw_query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };
    let path = percent_decode(raw_path);
    let mut query = HashMap::new();
    if let Some(qs) = raw_query {
        for pair in qs.split('&') {
            if pair.is_empty() {
                continue;
            }
            match pair.split_once('=') {
                Some((k, v)) => {
                    query.insert(percent_decode(k), percent_decode(v));
                }
                None => {
                    query.insert(percent_decode(pair), String::new());
                }
            }
        }
    }

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|_| ())?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
        if headers.len() > 64 {
            return Err(());
        }
    }

    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
        .min(MAX_BODY_BYTES);
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body).map_err(|_| ())?;
    }

    Ok(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn write_response(
    stream: &mut TcpStream,
    code: u16,
    content_type: &str,
    body: &[u8],
    extra: &[(&str, &str)],
) {
    let reason = match code {
        200 => "OK",
        202 => "Accepted",
        207 => "Multi-Status",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "OK",
    };
    let mut hdr = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        code,
        reason,
        content_type,
        body.len()
    );
    for (k, v) in extra {
        let _ = write!(hdr, "{}: {}\r\n", k, v);
    }
    hdr.push_str("\r\n");
    let _ = stream.write_all(hdr.as_bytes());
    let _ = stream.write_all(body);
}

fn write_json(stream: &mut TcpStream, code: u16, body: &str) {
    write_response(
        stream,
        code,
        "application/json; charset=utf-8",
        body.as_bytes(),
        &[("Cache-Control", "no-store")],
    );
}

fn write_json_err(stream: &mut TcpStream, code: u16, msg: &str) {
    let body = format!("{{\"ok\":false,\"error\":{}}}", json_string(msg));
    write_json(stream, code, &body);
}

fn write_simple_error(mut stream: TcpStream, code: u16, msg: &str) -> std::io::Result<()> {
    write_response(&mut stream, code, "text/plain; charset=utf-8", msg.as_bytes(), &[]);
    Ok(())
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                    if let Ok(v) = u8::from_str_radix(hex, 16) {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                }
                out.push(b'%');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode_uri(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn mime_for_path(p: &Path) -> &'static str {
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "wmv" => "video/x-ms-wmv",
        "flv" => "video/x-flv",
        "mpg" | "mpeg" => "video/mpeg",
        "3gp" => "video/3gpp",
        "ts" | "m2ts" | "mts" => "video/mp2t",
        "hevc" | "h265" | "265" => "video/hevc",
        "h264" | "264" => "video/h264",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" | "heif" => "image/heic",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "m4a" | "aac" => "audio/mp4",
        "ogg" | "opus" => "audio/ogg",
        "pdf" => "application/pdf",
        "txt" | "md" | "log" | "conf" | "ini" | "yaml" | "yml" | "toml" | "rs" | "py" | "sh"
        | "csv" => "text/plain; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "application/javascript; charset=utf-8",
        _ => "application/octet-stream",
    }
}
