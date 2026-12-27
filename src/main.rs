mod http;
mod index;
mod json;
mod sha256;

use std::env;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use std::thread;

use crate::index::FileIndex;

fn main() {
    let mut root = PathBuf::from("/mnt");
    let mut bind = String::from("0.0.0.0:8090");
    let mut manifest = PathBuf::from("/root/quietfm/manifest.tsv");
    let mut quiet = true;
    let mut sync_on_start = false;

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
            "--verbose" => quiet = false,
            "--quiet" => quiet = true,
            "--sync-on-start" => sync_on_start = true,
            "-h" | "--help" => {
                println!(
                    "quietfm [--root DIR] [--bind ADDR:PORT] [--manifest FILE] [--quiet|--verbose] [--sync-on-start]"
                );
                return;
            }
            _ => {}
        }
    }

    let idx = match FileIndex::new(root, manifest) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("error: {}", e);
            process::exit(1);
        }
    };

    // Only touch the disk on startup if no manifest exists yet (or explicitly requested).
    if !idx.has_data() || sync_on_start {
        let bg = Arc::clone(&idx);
        thread::spawn(move || {
            let _ = bg.sync_incremental(false, "");
        });
    }

    if let Err(e) = http::serve(&bind, idx, quiet) {
        eprintln!("error: {}", e);
        process::exit(1);
    }
}
