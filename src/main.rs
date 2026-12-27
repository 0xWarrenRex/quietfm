mod http;
mod index;
mod json;
mod sha256;
mod transcode;

use std::env;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::Arc;
use std::thread;

use crate::index::{unix_now, FileIndex};
use crate::transcode::Transcoder;

fn main() {
    let mut root = PathBuf::from("/mnt");
    let mut bind = String::from("0.0.0.0:8090");
    let mut manifest = PathBuf::from("/root/quietfm/manifest.tsv");
    let mut ffmpeg_path: Option<PathBuf> = None;
    let mut ffprobe_path: Option<PathBuf> = None;
    let mut quiet = true;
    let mut sync_on_start = false;
    let mut idle_thumbs = true;
    let mut idle_secs: u64 = 30;
    let mut thumb_max_mb: u64 = 250;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => {
                if let Some(v) = args.next() {
                    root = PathBuf::from(v);
                }
            }
            "--bind" => {
                if let Some(v) = args.next() {
                    bind = v;
                }
            }
            "--manifest" => {
                if let Some(v) = args.next() {
                    manifest = PathBuf::from(v);
                }
            }
            "--ffmpeg" => {
                if let Some(v) = args.next() {
                    ffmpeg_path = Some(PathBuf::from(v));
                }
            }
            "--ffprobe" => {
                if let Some(v) = args.next() {
                    ffprobe_path = Some(PathBuf::from(v));
                }
            }
            "--idle-secs" => {
                if let Some(v) = args.next() {
                    if let Ok(n) = v.parse::<u64>() {
                        idle_secs = n;
                    }
                }
            }
            "--thumb-max-mb" => {
                if let Some(v) = args.next() {
                    if let Ok(n) = v.parse::<u64>() {
                        thumb_max_mb = n;
                    }
                }
            }
            "--no-idle-thumbs" => idle_thumbs = false,
            "--verbose" => quiet = false,
            "--quiet" => quiet = true,
            "--sync-on-start" => sync_on_start = true,
            "-h" | "--help" => {
                println!(
                    "quietfm [--root DIR] [--bind ADDR:PORT] [--manifest FILE] [--ffmpeg BIN] [--ffprobe BIN] [--idle-secs N] [--thumb-max-mb N] [--no-idle-thumbs] [--quiet|--verbose] [--sync-on-start]"
                );
                return;
            }
            _ => {}
        }
    }

    let thumb_dir = manifest
        .parent()
        .map(|p| p.join("thumbs"))
        .unwrap_or_else(|| PathBuf::from("/root/quietfm/thumbs"));

    let idx = match FileIndex::new(root, manifest) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("error: {}", e);
            process::exit(1);
        }
    };

    let transcoder = Transcoder::detect(ffmpeg_path, ffprobe_path, thumb_dir);
    let active_conns = Arc::new(AtomicUsize::new(0));
    let last_activity_unix = Arc::new(AtomicU64::new(unix_now()));

    // Only touch the disk on startup if no manifest exists yet (or explicitly requested).
    if !idx.has_data() || sync_on_start {
        let bg = Arc::clone(&idx);
        thread::spawn(move || {
            let _ = bg.sync_incremental(false, "");
        });
    }

    if idle_thumbs {
        transcoder.start_idle_pregen_worker(
            Arc::clone(&idx),
            Arc::clone(&active_conns),
            Arc::clone(&last_activity_unix),
            idle_secs,
            thumb_max_mb,
        );
    }

    if let Err(e) = http::serve(&bind, idx, transcoder, active_conns, last_activity_unix, quiet) {
        eprintln!("error: {}", e);
        process::exit(1);
    }
}
