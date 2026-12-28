use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::index::{unix_now, FileIndex};
use crate::sha256::Sha256;

const HLS_BASE_DIR: &str = "/tmp/quietfm-hls";
const HLS_IDLE_TIMEOUT_SECS: u64 = 90;
const MAX_PROBE_CACHE: usize = 256;
const MAX_FRAME_CACHE: usize = 64;
const MAX_THUMB_CONCURRENCY: usize = 2;
const MAX_HLS_SESSIONS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    P1080,
    P720,
    P480,
    Remux,
}

impl Quality {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "1080p" | "1080" => Some(Self::P1080),
            "720p" | "720" => Some(Self::P720),
            "480p" | "480" => Some(Self::P480),
            "remux" | "copy" => Some(Self::Remux),
            _ => None,
        }
    }

    pub fn max_height(self) -> u32 {
        match self {
            Self::P1080 => 1080,
            Self::P720 => 720,
            Self::P480 => 480,
            Self::Remux => 0,
        }
    }

    pub fn vaapi_qp(self) -> &'static str {
        match self {
            Self::P1080 => "24",
            Self::P720 => "25",
            Self::P480 => "27",
            Self::Remux => "24",
        }
    }

    pub fn x264_crf(self) -> &'static str {
        match self {
            Self::P1080 => "23",
            Self::P720 => "24",
            Self::P480 => "26",
            Self::Remux => "23",
        }
    }

    pub fn maxrate(self) -> (&'static str, &'static str) {
        match self {
            Self::P1080 => ("6000k", "12000k"),
            Self::P720 => ("3000k", "6000k"),
            Self::P480 => ("1400k", "2800k"),
            Self::Remux => ("0", "0"),
        }
    }

    pub fn audio_bitrate(self) -> &'static str {
        match self {
            Self::P1080 | Self::P720 => "128k",
            Self::P480 => "96k",
            Self::Remux => "192k",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct VideoMeta {
    pub duration: f64,
    pub bitrate: u64,
    pub width: u32,
    pub height: u32,
    pub video_codec: String,
    pub audio_codec: String,
    pub pix_fmt: String,
}

struct HlsSession {
    id: String,
    sid: String,
    dir: PathBuf,
    child: Child,
    last_access: Instant,
}

struct StreamSlot {
    pid: u32,
}

#[derive(Debug, Clone, Default)]
pub struct IdleThumbStats {
    pub enabled: bool,
    pub running: bool,
    pub completed: bool,
    pub cap_reached: bool,
    pub total_videos: u64,
    pub cached_videos: u64,
    pub generated_session: u64,
    pub failed_videos: u64,
    pub cache_bytes: u64,
    pub max_bytes: u64,
}

pub struct Transcoder {
    ffmpeg: Option<PathBuf>,
    ffprobe: Option<PathBuf>,
    pub hw_vaapi: bool,
    pub has_x264: bool,
    vaapi_device: String,
    thumb_dir: PathBuf,
    probe_cache: Mutex<HashMap<(String, i64), VideoMeta>>,
    frame_cache: Mutex<HashMap<String, Vec<u8>>>,
    thumb_sem: (Mutex<usize>, Condvar),
    hls_sessions: Mutex<HashMap<String, HlsSession>>,
    active_streams: Mutex<HashMap<String, StreamSlot>>,
    idle_stats: Mutex<IdleThumbStats>,
    seq: AtomicU64,
}

impl Transcoder {
    pub fn detect(
        ffmpeg_override: Option<PathBuf>,
        ffprobe_override: Option<PathBuf>,
        thumb_dir: PathBuf,
    ) -> Arc<Self> {
        let ffmpeg = find_tool(
            ffmpeg_override,
            "QUIETFM_FFMPEG",
            &["/usr/local/bin/quietfm-ffmpeg", "/usr/bin/ffmpeg", "ffmpeg"],
        );
        let ffprobe = find_tool(
            ffprobe_override,
            "QUIETFM_FFPROBE",
            &["/usr/local/bin/quietfm-ffprobe", "/usr/bin/ffprobe", "ffprobe"],
        );

        let vaapi_device = env::var("QUIETFM_VAAPI_DEVICE")
            .unwrap_or_else(|_| "/dev/dri/renderD128".to_string());
        let has_dri = Path::new(&vaapi_device).exists();

        let (hw_vaapi, has_x264) = if let Some(ref ff) = ffmpeg {
            let enc = probe_encoders(ff);
            (has_dri && enc.0, enc.1)
        } else {
            (false, false)
        };

        // Clean stale HLS temp dir from previous runs
        let _ = fs::remove_dir_all(HLS_BASE_DIR);

        let tc = Arc::new(Self {
            ffmpeg,
            ffprobe,
            hw_vaapi,
            has_x264,
            vaapi_device,
            thumb_dir,
            probe_cache: Mutex::new(HashMap::new()),
            frame_cache: Mutex::new(HashMap::new()),
            thumb_sem: (Mutex::new(0), Condvar::new()),
            hls_sessions: Mutex::new(HashMap::new()),
            active_streams: Mutex::new(HashMap::new()),
            idle_stats: Mutex::new(IdleThumbStats::default()),
            seq: AtomicU64::new(1),
        });

        // Background reaper for idle HLS sessions
        if tc.can_remux() {
            let weak = Arc::downgrade(&tc);
            thread::spawn(move || loop {
                thread::sleep(Duration::from_secs(15));
                match weak.upgrade() {
                    Some(t) => t.reap_idle_hls(),
                    None => break,
                }
            });
        }

        tc
    }

    pub fn can_transcode(&self) -> bool {
        self.ffmpeg.is_some() && (self.hw_vaapi || self.has_x264)
    }

    pub fn can_remux(&self) -> bool {
        self.ffmpeg.is_some()
    }

    pub fn engine_name(&self) -> &'static str {
        if self.hw_vaapi {
            "vaapi"
        } else if self.has_x264 {
            "x264"
        } else if self.ffmpeg.is_some() {
            "remux"
        } else {
            "none"
        }
    }

    pub fn probe(&self, rel_path: &str, abs_path: &Path) -> VideoMeta {
        let mtime_ms = fs::metadata(abs_path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let key = (rel_path.to_string(), mtime_ms);

        if let Ok(cache) = self.probe_cache.lock() {
            if let Some(m) = cache.get(&key) {
                return m.clone();
            }
        }

        let meta = match self.ffprobe {
            Some(ref fp) => run_ffprobe(fp, abs_path),
            None => VideoMeta::default(),
        };

        if let Ok(mut cache) = self.probe_cache.lock() {
            if cache.len() >= MAX_PROBE_CACHE {
                cache.clear();
            }
            cache.insert(key, meta.clone());
        }
        meta
    }

    fn build_ffmpeg_args(
        &self,
        abs_path: &Path,
        meta: &VideoMeta,
        quality: Quality,
        start_sec: f64,
        force_swdec: bool,
    ) -> Result<(Vec<String>, &'static str), String> {
        let mut args: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-nostdin".into(),
            "-fflags".into(),
            "+genpts+discardcorrupt".into(),
            "-err_detect".into(),
            "ignore_err".into(),
        ];

        if quality == Quality::Remux {
            if start_sec > 0.05 {
                args.push("-ss".into());
                args.push(format!("{:.3}", start_sec));
            }
            args.push("-i".into());
            args.push(abs_path.to_string_lossy().into_owned());
            args.extend([
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "0:a:0?".into(),
                "-sn".into(),
                "-c:v".into(),
                "copy".into(),
            ]);
            let audio_ok = matches!(meta.audio_codec.as_str(), "aac" | "mp3");
            if audio_ok {
                args.extend(["-c:a".into(), "copy".into()]);
            } else {
                args.extend([
                    "-c:a".into(),
                    "aac".into(),
                    "-ac".into(),
                    "2".into(),
                    "-b:a".into(),
                    quality.audio_bitrate().into(),
                ]);
            }
            args.extend(["-avoid_negative_ts".into(), "make_zero".into()]);
            return Ok((args, "remux"));
        }

        if !self.can_transcode() {
            return Err("transcoder unavailable on this device".into());
        }

        let target_h = compute_target_height(meta.height, quality.max_height());
        let use_full_vaapi_hwdec = !force_swdec && self.hw_vaapi && can_vaapi_hwdecode(meta);

        let engine = if use_full_vaapi_hwdec {
            args.extend([
                "-hwaccel".into(),
                "vaapi".into(),
                "-hwaccel_device".into(),
                self.vaapi_device.clone(),
                "-hwaccel_output_format".into(),
                "vaapi".into(),
            ]);
            if start_sec > 0.05 {
                args.push("-ss".into());
                args.push(format!("{:.3}", start_sec));
            }
            args.push("-i".into());
            args.push(abs_path.to_string_lossy().into_owned());
            args.extend([
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "0:a:0?".into(),
                "-sn".into(),
                "-vf".into(),
                format!("scale_vaapi=w=-2:h={}:format=nv12", target_h),
                "-c:v".into(),
                "h264_vaapi".into(),
                "-rc_mode".into(),
                "CQP".into(),
                "-qp".into(),
                quality.vaapi_qp().into(),
                "-g".into(),
                "60".into(),
                "-c:a".into(),
                "aac".into(),
                "-ac".into(),
                "2".into(),
                "-b:a".into(),
                quality.audio_bitrate().into(),
                "-avoid_negative_ts".into(),
                "make_zero".into(),
            ]);
            "vaapi"
        } else if self.hw_vaapi {
            args.extend(["-vaapi_device".into(), self.vaapi_device.clone()]);
            if start_sec > 0.05 {
                args.push("-ss".into());
                args.push(format!("{:.3}", start_sec));
            }
            args.push("-i".into());
            args.push(abs_path.to_string_lossy().into_owned());
            args.extend([
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "0:a:0?".into(),
                "-sn".into(),
                "-vf".into(),
                format!("scale=-2:{},format=nv12,hwupload", target_h),
                "-c:v".into(),
                "h264_vaapi".into(),
                "-rc_mode".into(),
                "CQP".into(),
                "-qp".into(),
                quality.vaapi_qp().into(),
                "-g".into(),
                "60".into(),
                "-c:a".into(),
                "aac".into(),
                "-ac".into(),
                "2".into(),
                "-b:a".into(),
                quality.audio_bitrate().into(),
                "-avoid_negative_ts".into(),
                "make_zero".into(),
            ]);
            "vaapi-swdec"
        } else {
            let (maxrate, bufsize) = quality.maxrate();
            if start_sec > 0.05 {
                args.push("-ss".into());
                args.push(format!("{:.3}", start_sec));
            }
            args.push("-i".into());
            args.push(abs_path.to_string_lossy().into_owned());
            args.extend([
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "0:a:0?".into(),
                "-sn".into(),
                "-vf".into(),
                format!("scale=-2:{},format=yuv420p", target_h),
                "-c:v".into(),
                "libx264".into(),
                "-preset".into(),
                "veryfast".into(),
                "-profile:v".into(),
                "high".into(),
                "-crf".into(),
                quality.x264_crf().into(),
                "-maxrate".into(),
                maxrate.into(),
                "-bufsize".into(),
                bufsize.into(),
                "-g".into(),
                "60".into(),
                "-c:a".into(),
                "aac".into(),
                "-ac".into(),
                "2".into(),
                "-b:a".into(),
                quality.audio_bitrate().into(),
                "-avoid_negative_ts".into(),
                "make_zero".into(),
            ]);
            "x264"
        };

        Ok((args, engine))
    }

    pub fn spawn_fmp4_stream(
        &self,
        rel_path: &str,
        abs_path: &Path,
        quality: Quality,
        start_sec: f64,
        sid: &str,
        force_swdec: bool,
    ) -> Result<(Child, &'static str), String> {
        let ff = self
            .ffmpeg
            .as_ref()
            .ok_or_else(|| "ffmpeg not installed".to_string())?;
        let meta = self.probe(rel_path, abs_path);
        let (mut args, engine) =
            self.build_ffmpeg_args(abs_path, &meta, quality, start_sec, force_swdec)?;

        args.extend([
            "-movflags".into(),
            "frag_keyframe+empty_moov+default_base_moof".into(),
            "-f".into(),
            "mp4".into(),
            "pipe:1".into(),
        ]);

        // Cancel any previous stream belonging to the same browser tab sid
        if !sid.is_empty() {
            self.kill_stream_by_sid(sid);
        }

        let child = Command::new(ff)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to spawn ffmpeg: {}", e))?;

        if !sid.is_empty() {
            if let Ok(mut map) = self.active_streams.lock() {
                map.insert(sid.to_string(), StreamSlot { pid: child.id() });
            }
        }

        Ok((child, engine))
    }

    pub fn finish_stream(&self, sid: &str, pid: u32) {
        if sid.is_empty() {
            return;
        }
        if let Ok(mut map) = self.active_streams.lock() {
            if map.get(sid).map(|s| s.pid == pid).unwrap_or(false) {
                map.remove(sid);
            }
        }
    }

    pub fn kill_stream_by_sid(&self, sid: &str) {
        let old_pid = if let Ok(mut map) = self.active_streams.lock() {
            map.remove(sid).map(|s| s.pid)
        } else {
            None
        };
        if let Some(pid) = old_pid {
            kill_pid(pid);
        }
    }

    pub fn start_hls(
        &self,
        rel_path: &str,
        abs_path: &Path,
        quality: Quality,
        start_sec: f64,
        sid: &str,
    ) -> Result<(String, String), String> {
        let meta = self.probe(rel_path, abs_path);
        match self.start_hls_once(abs_path, &meta, quality, start_sec, sid, false) {
            Ok(res) => Ok(res),
            Err(first_err) => {
                // If full VA-API hwdec failed on a tricky seek point (e.g. non-IDR HEVC/10-bit GOP),
                // automatically retry with CPU decode + VA-API hardware encode.
                if self.hw_vaapi && quality != Quality::Remux && can_vaapi_hwdecode(&meta) {
                    self.start_hls_once(abs_path, &meta, quality, start_sec, sid, true)
                        .map_err(|_| first_err)
                } else {
                    Err(first_err)
                }
            }
        }
    }

    fn start_hls_once(
        &self,
        abs_path: &Path,
        meta: &VideoMeta,
        quality: Quality,
        start_sec: f64,
        sid: &str,
        force_swdec: bool,
    ) -> Result<(String, String), String> {
        let ff = self
            .ffmpeg
            .as_ref()
            .ok_or_else(|| "ffmpeg not installed".to_string())?;
        let (mut args, engine) =
            self.build_ffmpeg_args(abs_path, meta, quality, start_sec, force_swdec)?;

        // Stop any existing HLS session for the same tab sid atomically before spawning
        if !sid.is_empty() {
            self.stop_hls_by_sid(sid);
        }

        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let id = format!("s{}_{}", unix_now(), n);
        let dir = PathBuf::from(HLS_BASE_DIR).join(&id);
        fs::create_dir_all(&dir).map_err(|e| format!("failed to create hls dir: {}", e))?;

        let playlist = dir.join("index.m3u8");
        let seg_pattern = dir.join("seg_%04d.ts");

        args.extend([
            "-f".into(),
            "hls".into(),
            "-hls_time".into(),
            "2".into(),
            "-hls_list_size".into(),
            "0".into(),
            "-hls_playlist_type".into(),
            "event".into(),
            "-hls_flags".into(),
            "independent_segments+temp_file".into(),
            "-hls_segment_filename".into(),
            seg_pattern.to_string_lossy().into_owned(),
            playlist.to_string_lossy().into_owned(),
        ]);

        let child = Command::new(ff)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                let _ = fs::remove_dir_all(&dir);
                format!("failed to spawn ffmpeg hls: {}", e)
            })?;

        {
            let mut map = self
                .hls_sessions
                .lock()
                .map_err(|_| "hls lock poisoned".to_string())?;
            while map.len() >= MAX_HLS_SESSIONS {
                if let Some(oldest_id) = map
                    .values()
                    .min_by_key(|s| s.last_access)
                    .map(|s| s.id.clone())
                {
                    if let Some(mut old) = map.remove(&oldest_id) {
                        let _ = old.child.kill();
                        let _ = old.child.wait();
                        let _ = fs::remove_dir_all(&old.dir);
                    }
                } else {
                    break;
                }
            }
            map.insert(
                id.clone(),
                HlsSession {
                    id: id.clone(),
                    sid: sid.to_string(),
                    dir: dir.clone(),
                    child,
                    last_access: Instant::now(),
                },
            );
        }

        // Wait up to 12 seconds for first segment + playlist to appear
        let first_seg = dir.join("seg_0000.ts");
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            if playlist.exists() && first_seg.exists() {
                return Ok((id, engine.to_string()));
            }
            // Check if ffmpeg exited early with error
            let exited_empty = if let Ok(mut map) = self.hls_sessions.lock() {
                if let Some(sess) = map.get_mut(&id) {
                    matches!(sess.child.try_wait(), Ok(Some(_))) && !playlist.exists()
                } else {
                    true
                }
            } else {
                true
            };
            if exited_empty {
                self.stop_hls_by_id(&id);
                return Err("ffmpeg exited before producing video segments".into());
            }
            thread::sleep(Duration::from_millis(120));
        }

        if playlist.exists() {
            Ok((id, engine.to_string()))
        } else {
            self.stop_hls_by_id(&id);
            Err("timed out waiting for transcoder startup".into())
        }
    }

    pub fn resolve_hls_file(&self, id: &str, filename: &str) -> Option<PathBuf> {
        if !is_safe_token(id) || !is_safe_hls_filename(filename) {
            return None;
        }
        let mut map = self.hls_sessions.lock().ok()?;
        let sess = map.get_mut(id)?;
        sess.last_access = Instant::now();
        let p = sess.dir.join(filename);
        if p.is_file() {
            Some(p)
        } else {
            None
        }
    }

    pub fn stop_hls_by_id(&self, id: &str) {
        let removed = if let Ok(mut map) = self.hls_sessions.lock() {
            map.remove(id)
        } else {
            None
        };
        if let Some(mut sess) = removed {
            let _ = sess.child.kill();
            let _ = sess.child.wait();
            let _ = fs::remove_dir_all(&sess.dir);
        }
    }

    pub fn stop_hls_by_sid(&self, sid: &str) {
        if sid.is_empty() {
            return;
        }
        let to_remove: Vec<HlsSession> = if let Ok(mut map) = self.hls_sessions.lock() {
            let ids: Vec<String> = map
                .values()
                .filter(|s| s.sid == sid)
                .map(|s| s.id.clone())
                .collect();
            ids.into_iter().filter_map(|i| map.remove(&i)).collect()
        } else {
            Vec::new()
        };
        for mut sess in to_remove {
            let _ = sess.child.kill();
            let _ = sess.child.wait();
            let _ = fs::remove_dir_all(&sess.dir);
        }
    }

    pub fn idle_thumb_stats(&self) -> IdleThumbStats {
        self.idle_stats
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    pub fn active_playback_counts(&self) -> (usize, usize) {
        let streams = self.active_streams.lock().map(|m| m.len()).unwrap_or(0);
        let hls = self.hls_sessions.lock().map(|m| m.len()).unwrap_or(0);
        (streams, hls)
    }

    pub fn has_active_playback(&self) -> bool {
        let (streams, hls) = self.active_playback_counts();
        streams > 0 || hls > 0
    }

    pub fn start_idle_pregen_worker(
        self: &Arc<Self>,
        index: Arc<FileIndex>,
        active_conns: Arc<AtomicUsize>,
        last_activity_unix: Arc<AtomicU64>,
        idle_secs: u64,
        max_mb: u64,
    ) {
        if self.ffmpeg.is_none() || max_mb == 0 {
            return;
        }
        let max_bytes = max_mb.saturating_mul(1024 * 1024);
        if let Ok(mut st) = self.idle_stats.lock() {
            st.enabled = true;
            st.max_bytes = max_bytes;
        }

        let tc = Arc::clone(self);
        thread::spawn(move || {
            let mut completed_root_hash = String::new();
            let mut failed_keys: HashSet<String> = HashSet::new();
            let is_idle_now = || -> bool {
                if active_conns.load(Ordering::Relaxed) > 0 {
                    return false;
                }
                if index.syncing.load(Ordering::Relaxed) {
                    return false;
                }
                if tc.has_active_playback() {
                    return false;
                }
                let last = last_activity_unix.load(Ordering::Relaxed);
                unix_now().saturating_sub(last) >= idle_secs
            };

            // Give startup a brief quiet grace period before first check
            thread::sleep(Duration::from_secs(5));

            loop {
                if !is_idle_now() {
                    if let Ok(mut st) = tc.idle_stats.lock() {
                        st.running = false;
                    }
                    thread::sleep(Duration::from_secs(5));
                    continue;
                }

                let (root_hash, videos) = index.snapshot_videos();
                if root_hash.is_empty() {
                    thread::sleep(Duration::from_secs(5));
                    continue;
                }

                // Already finished pre-generating for this exact Merkle tree; sleep completely (0 disk I/O)
                if root_hash == completed_root_hash {
                    if let Ok(mut st) = tc.idle_stats.lock() {
                        st.running = false;
                        st.completed = true;
                    }
                    thread::sleep(Duration::from_secs(10));
                    continue;
                }

                let mut cache_bytes = calc_dir_bytes(&tc.thumb_dir);
                let total = videos.len() as u64;
                let mut cached_count: u64 = 0;
                let mut failed_count: u64 = 0;
                let mut interrupted = false;
                let mut cap_reached = false;

                if let Ok(mut st) = tc.idle_stats.lock() {
                    st.running = true;
                    st.completed = false;
                    st.cap_reached = false;
                    st.total_videos = total;
                    st.cache_bytes = cache_bytes;
                }

                for (rel, size, mtime_ms) in &videos {
                    if !is_idle_now() {
                        interrupted = true;
                        break;
                    }

                    let key = thumb_cache_key(rel, *size, *mtime_ms);
                    let shard_dir = tc.thumb_dir.join(&key[..2]);
                    let cache_path = shard_dir.join(format!("{}.jpg", key));

                    if cache_path.is_file() {
                        cached_count += 1;
                        continue;
                    }
                    if failed_keys.contains(&key) {
                        failed_count += 1;
                        continue;
                    }
                    if cache_bytes >= max_bytes {
                        cap_reached = true;
                        break;
                    }

                    // Extract single frame gently while still idle
                    let abs = match index.resolve_existing_safe(rel) {
                        Ok((_, p)) if p.is_file() => p,
                        _ => {
                            failed_keys.insert(key);
                            failed_count += 1;
                            continue;
                        }
                    };

                    match tc.generate_thumb_for_key(&key, &abs, true) {
                        Ok(written_len) => {
                            cached_count += 1;
                            cache_bytes = cache_bytes.saturating_add(written_len);
                            if let Ok(mut st) = tc.idle_stats.lock() {
                                st.cached_videos = cached_count;
                                st.generated_session += 1;
                                st.failed_videos = failed_count;
                                st.cache_bytes = cache_bytes;
                            }
                        }
                        Err(_) => {
                            failed_keys.insert(key);
                            failed_count += 1;
                            if let Ok(mut st) = tc.idle_stats.lock() {
                                st.failed_videos = failed_count;
                            }
                        }
                    }

                    // Gentle pacing so router stays completely cool and quiet
                    thread::sleep(Duration::from_millis(150));
                }

                if let Ok(mut st) = tc.idle_stats.lock() {
                    st.running = false;
                    st.total_videos = total;
                    st.cached_videos = cached_count;
                    st.failed_videos = failed_count;
                    st.cache_bytes = cache_bytes;
                    st.cap_reached = cap_reached;
                    st.completed = !interrupted;
                }

                if !interrupted {
                    completed_root_hash = root_hash;
                    thread::sleep(Duration::from_secs(10));
                } else {
                    // User became active; back off cleanly until idle again
                    thread::sleep(Duration::from_secs(3));
                }
            }
        });
    }

    fn generate_thumb_for_key(
        &self,
        key: &str,
        abs_path: &Path,
        low_threads: bool,
    ) -> Result<u64, String> {
        let ff = self
            .ffmpeg
            .as_ref()
            .ok_or_else(|| "ffmpeg not installed".to_string())?;
        let cache_dir = self.thumb_dir.join(&key[..2]);
        let cache_path = cache_dir.join(format!("{}.jpg", key));

        let _permit = self.acquire_thumb_permit();
        if let Ok(m) = fs::metadata(&cache_path) {
            if m.len() > 0 {
                return Ok(m.len());
            }
        }

        let jpg = match extract_jpeg_frame(ff, abs_path, 12, 220, 7, low_threads) {
            Ok(b) if b.len() > 256 => b,
            _ => extract_jpeg_frame(ff, abs_path, 0, 220, 7, low_threads)?,
        };

        fs::create_dir_all(&cache_dir).map_err(|e| e.to_string())?;
        let tmp = cache_dir.join(format!(
            "{}.tmp.{}",
            key,
            self.seq.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&tmp, &jpg).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &cache_path).map_err(|e| e.to_string())?;
        Ok(jpg.len() as u64)
    }

    pub fn read_cached_thumb(&self, rel_path: &str, size: u64, mtime_ms: i64) -> Option<Vec<u8>> {
        let key = thumb_cache_key(rel_path, size, mtime_ms);
        let cache_path = self.thumb_dir.join(&key[..2]).join(format!("{}.jpg", key));
        fs::read(&cache_path).ok().filter(|b| !b.is_empty())
    }

    pub fn get_or_create_thumb(&self, rel_path: &str, abs_path: &Path) -> Result<Vec<u8>, String> {
        let ff = self
            .ffmpeg
            .as_ref()
            .ok_or_else(|| "ffmpeg not installed".to_string())?;
        let meta = fs::metadata(abs_path).map_err(|e| e.to_string())?;
        let size = meta.len();
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        let key = thumb_cache_key(rel_path, size, mtime_ms);
        let shard = &key[..2];
        let cache_dir = self.thumb_dir.join(shard);
        let cache_path = cache_dir.join(format!("{}.jpg", key));

        // Fast path: served straight from router SSD cache without waking HDD
        if let Ok(bytes) = fs::read(&cache_path) {
            if !bytes.is_empty() {
                return Ok(bytes);
            }
        }

        let _permit = self.acquire_thumb_permit();

        // Double-check cache after waiting for permit
        if let Ok(bytes) = fs::read(&cache_path) {
            if !bytes.is_empty() {
                return Ok(bytes);
            }
        }

        // Grab a frame at 12s to skip black intros; fallback to 0s for short clips
        let jpg = match extract_jpeg_frame(ff, abs_path, 12, 220, 7, false) {
            Ok(b) if b.len() > 256 => b,
            _ => extract_jpeg_frame(ff, abs_path, 0, 220, 7, false)?,
        };

        if fs::create_dir_all(&cache_dir).is_ok() {
            let tmp = cache_dir.join(format!("{}.tmp.{}", key, self.seq.fetch_add(1, Ordering::Relaxed)));
            if fs::write(&tmp, &jpg).is_ok() {
                let _ = fs::rename(&tmp, &cache_path);
            }
        }
        Ok(jpg)
    }

    pub fn extract_seek_frame(
        &self,
        rel_path: &str,
        abs_path: &Path,
        sec: u64,
        width: u32,
    ) -> Result<Vec<u8>, String> {
        let ff = self
            .ffmpeg
            .as_ref()
            .ok_or_else(|| "ffmpeg not installed".to_string())?;
        let w = width.clamp(120, 360) & !1;
        let cache_key = format!("{}|{}|{}", rel_path, sec, w);

        if let Ok(cache) = self.frame_cache.lock() {
            if let Some(b) = cache.get(&cache_key) {
                return Ok(b.clone());
            }
        }

        let _permit = self.acquire_thumb_permit();
        let jpg = match extract_jpeg_frame(ff, abs_path, sec, w, 7, false) {
            Ok(b) if b.len() > 256 => b,
            _ if sec > 0 => extract_jpeg_frame(ff, abs_path, sec.saturating_sub(2), w, 7, false)?,
            Err(e) => return Err(e),
            Ok(b) => b,
        };

        if let Ok(mut cache) = self.frame_cache.lock() {
            if cache.len() >= MAX_FRAME_CACHE {
                cache.clear();
            }
            cache.insert(cache_key, jpg.clone());
        }
        Ok(jpg)
    }

    fn acquire_thumb_permit(&self) -> ThumbPermit<'_> {
        let (lock, cvar) = &self.thumb_sem;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= MAX_THUMB_CONCURRENCY {
            active = cvar.wait(active).unwrap_or_else(|e| e.into_inner());
        }
        *active += 1;
        ThumbPermit { sem: &self.thumb_sem }
    }

    fn reap_idle_hls(&self) {
        let now = Instant::now();
        let expired: Vec<HlsSession> = if let Ok(mut map) = self.hls_sessions.lock() {
            let ids: Vec<String> = map
                .values()
                .filter(|s| {
                    now.duration_since(s.last_access) > Duration::from_secs(HLS_IDLE_TIMEOUT_SECS)
                })
                .map(|s| s.id.clone())
                .collect();
            ids.into_iter().filter_map(|i| map.remove(&i)).collect()
        } else {
            Vec::new()
        };
        for mut sess in expired {
            let _ = sess.child.kill();
            let _ = sess.child.wait();
            let _ = fs::remove_dir_all(&sess.dir);
        }
    }
}

struct ThumbPermit<'a> {
    sem: &'a (Mutex<usize>, Condvar),
}

impl<'a> Drop for ThumbPermit<'a> {
    fn drop(&mut self) {
        let (lock, cvar) = self.sem;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        cvar.notify_one();
    }
}

fn thumb_cache_key(rel_path: &str, size: u64, mtime_ms: i64) -> String {
    let mut h = Sha256::new();
    h.update(b"THUMB_V1\0");
    h.update(rel_path.as_bytes());
    h.update(b"\0");
    h.update(&size.to_le_bytes());
    h.update(&mtime_ms.to_le_bytes());
    h.finalize_hex()[..24].to_string()
}

fn calc_dir_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if let Ok(m) = ent.metadata() {
            if m.is_dir() {
                total = total.saturating_add(calc_dir_bytes(&p));
            } else {
                total = total.saturating_add(m.len());
            }
        }
    }
    total
}

fn extract_jpeg_frame(
    ffmpeg: &Path,
    abs_path: &Path,
    sec: u64,
    width: u32,
    qscale: u8,
    low_threads: bool,
) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    if low_threads {
        cmd.args(["-threads", "1"]);
    }
    if sec > 0 {
        cmd.args(["-ss", &sec.to_string()]);
    }
    cmd.arg("-i")
        .arg(abs_path)
        .args([
            "-map",
            "0:V:0",
            "-frames:v",
            "1",
            "-vf",
            &format!("scale={}:-2", width),
            "-q:v",
            &qscale.to_string(),
            "-f",
            "image2",
            "-vcodec",
            "mjpeg",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null());

    let out = cmd
        .output()
        .map_err(|e| format!("failed to run ffmpeg frame extract: {}", e))?;
    if out.stdout.is_empty() {
        return Err("empty frame output".into());
    }
    Ok(out.stdout)
}

pub fn is_4k_resolution(width: u32, height: u32) -> bool {
    width >= 3840 || height >= 2160
}

pub fn compute_target_height(src_h: u32, max_h: u32) -> u32 {
    if max_h == 0 {
        return if src_h >= 2 { src_h & !1 } else { 1080 };
    }
    let h = if src_h > 0 && src_h < max_h {
        src_h
    } else {
        max_h
    };
    let even = h & !1;
    if even < 240 { 240 } else { even }
}

fn can_vaapi_hwdecode(meta: &VideoMeta) -> bool {
    let codec_ok = matches!(
        meta.video_codec.as_str(),
        "h264" | "hevc" | "vp8" | "vp9" | "mpeg2video" | "vc1"
    );
    let pix_ok = meta.pix_fmt.is_empty()
        || matches!(
            meta.pix_fmt.as_str(),
            "yuv420p" | "yuvj420p" | "nv12" | "yuv420p10le" | "p010le"
        );
    codec_ok && pix_ok
}

fn find_tool(override_path: Option<PathBuf>, env_key: &str, candidates: &[&str]) -> Option<PathBuf> {
    if let Some(p) = override_path {
        if check_exec(&p) {
            return Some(p);
        }
    }
    if let Ok(v) = env::var(env_key) {
        let p = PathBuf::from(v);
        if check_exec(&p) {
            return Some(p);
        }
    }
    for c in candidates {
        let p = PathBuf::from(c);
        if check_exec(&p) {
            return Some(p);
        }
    }
    None
}

fn check_exec(path: &Path) -> bool {
    Command::new(path)
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn probe_encoders(ffmpeg: &Path) -> (bool, bool) {
    let out = match Command::new(ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Ok(o) => o,
        Err(_) => return (false, false),
    };
    let txt = String::from_utf8_lossy(&out.stdout);
    (txt.contains("h264_vaapi"), txt.contains("libx264"))
}

fn run_ffprobe(ffprobe: &Path, abs_path: &Path) -> VideoMeta {
    let out = match Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration,bit_rate:stream=codec_type,codec_name,width,height,pix_fmt",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(abs_path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return VideoMeta::default(),
    };

    let txt = String::from_utf8_lossy(&out.stdout);
    let mut meta = VideoMeta::default();

    // Parse sections: each stream block starts at codec_name/codec_type and ends before next stream or format
    let mut cur_type = String::new();
    let mut cur_codec = String::new();
    let mut cur_w: u32 = 0;
    let mut cur_h: u32 = 0;
    let mut cur_pix = String::new();

    let flush_stream = |m: &mut VideoMeta,
                        ct: &mut String,
                        cc: &mut String,
                        cw: &mut u32,
                        ch: &mut u32,
                        cp: &mut String| {
        if ct == "video" && m.video_codec.is_empty() {
            m.video_codec = cc.to_ascii_lowercase();
            m.width = *cw;
            m.height = *ch;
            m.pix_fmt = cp.to_ascii_lowercase();
        } else if ct == "audio" && m.audio_codec.is_empty() {
            m.audio_codec = cc.to_ascii_lowercase();
        }
        ct.clear();
        cc.clear();
        *cw = 0;
        *ch = 0;
        cp.clear();
    };

    for line in txt.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "codec_name" => {
                if !cur_codec.is_empty() || !cur_type.is_empty() {
                    flush_stream(
                        &mut meta,
                        &mut cur_type,
                        &mut cur_codec,
                        &mut cur_w,
                        &mut cur_h,
                        &mut cur_pix,
                    );
                }
                cur_codec = v.to_string();
            }
            "codec_type" => {
                cur_type = v.to_string();
            }
            "width" => {
                cur_w = v.parse().unwrap_or(0);
            }
            "height" => {
                cur_h = v.parse().unwrap_or(0);
            }
            "pix_fmt" => {
                cur_pix = v.to_string();
            }
            "duration" => {
                flush_stream(
                    &mut meta,
                    &mut cur_type,
                    &mut cur_codec,
                    &mut cur_w,
                    &mut cur_h,
                    &mut cur_pix,
                );
                if let Ok(d) = v.parse::<f64>() {
                    if d.is_finite() && d > 0.0 {
                        meta.duration = d;
                    }
                }
            }
            "bit_rate" => {
                if let Ok(b) = v.parse::<u64>() {
                    meta.bitrate = b;
                }
            }
            _ => {}
        }
    }
    flush_stream(
        &mut meta,
        &mut cur_type,
        &mut cur_codec,
        &mut cur_w,
        &mut cur_h,
        &mut cur_pix,
    );
    meta
}

fn is_safe_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_safe_hls_filename(s: &str) -> bool {
    if s == "index.m3u8" {
        return true;
    }
    s.starts_with("seg_")
        && s.ends_with(".ts")
        && s.len() <= 20
        && s[4..s.len() - 3].bytes().all(|b| b.is_ascii_digit())
}

#[cfg(unix)]
fn kill_pid(pid: u32) {
    let _ = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(not(unix))]
fn kill_pid(_pid: u32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_target_height_no_upscale() {
        assert_eq!(compute_target_height(2160, 1080), 1080);
        assert_eq!(compute_target_height(1080, 1080), 1080);
        assert_eq!(compute_target_height(720, 1080), 720);
        assert_eq!(compute_target_height(721, 1080), 720);
        assert_eq!(compute_target_height(0, 720), 720);
        assert_eq!(compute_target_height(2160, 480), 480);
    }

    #[test]
    fn test_is_4k_resolution() {
        assert!(is_4k_resolution(3840, 2160));
        assert!(is_4k_resolution(3840, 1600));
        assert!(is_4k_resolution(2160, 3840));
        assert!(is_4k_resolution(4096, 2160));
        assert!(!is_4k_resolution(2560, 1440));
        assert!(!is_4k_resolution(1920, 1080));
        assert!(!is_4k_resolution(1280, 720));
        assert!(!is_4k_resolution(0, 0));
    }

    #[test]
    fn test_hls_filename_validation() {
        assert!(is_safe_hls_filename("index.m3u8"));
        assert!(is_safe_hls_filename("seg_0000.ts"));
        assert!(!is_safe_hls_filename("../etc/passwd"));
        assert!(!is_safe_hls_filename("seg_0000.ts.tmp"));
    }
}
