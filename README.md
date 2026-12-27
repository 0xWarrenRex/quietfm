# QuietFM

**轻量级、静默、多硬盘 Web 文件管理器（纯 Rust 零第三方依赖，专为 OpenWrt / iStoreOS / 软路由与家用 NAS 设计）**

Lightweight, quiet, multi-disk web file manager written in pure Rust with zero third-party crate dependencies — built for OpenWrt, iStoreOS, soft routers, and home NAS boxes.

---

## 核心特性 · Features

- **每层完整递归统计 · Full Per-Level Recursive Stats**
  - 每一层目录完整显示递归总文件数、递归子目录数、本层直属数量与总大小（含可视化占比条），支持按名称 / 大小 / 数量 / 修改时间排序。
- **静默不反复查盘 · Quiet Merkle Hash Manifest**
  - 为每层目录建立 SHA-256 树形 Merkle Hash 清单（`manifest.tsv`，原子落盘）。
  - 日常浏览、统计、全盘搜索全部 **0 查盘（纯内存响应）**，避免唤醒休眠硬盘。
  - 增量刷新时仅校验目录 `mtime` 与 Hash，**未变动目录直接跳过**，只有 Hash 真正变动的层级才会重算文件大小并更新清单。
- **多硬盘自动聚合 + 挂载点防误删 · Multi-Disk & Mount Protection**
  - 默认以 `/mnt` 为根目录，自动覆盖所有挂载分区（`sda1` / `sdb1` 等），内置块设备热插拔防抖钩子，新插硬盘自动增量索引。
  - 自动识别挂载点，阻止对任意硬盘根目录执行删除、重命名或移动；跨文件系统移动自动回退安全拷贝+清理。
- **移动端深度优化 + 直接播视频/看图 · Mobile-First UI & Media Viewer**
  - 移动端自动隐藏数量与 Hash，精简为紧凑双行列表；操作默认折叠为三点按钮（`⋯`），支持**左右手模式切换并长期记忆本设备习惯**。
  - 点击文件名即可直接播放视频或大图灯箱查看图片：列表视频支持**严格视口按需加载封面截图（路由 SSD + 设备端 IndexedDB 双层持久缓存，二次访问 0 网络请求、0 唤醒机械硬盘）**；播放窗口支持**上下拖动调位**、**拖拽进度条实时画面预览**、**图标化上下集（左手放右侧 / 右手放左侧）**、**默认 15 秒快进/快退**，以及**按住视频画面左右半区连续 15 秒快退/快进跳转（左手模式自动镜像）**。
- **实时转封装 / 硬件转码与画质切换 · Real-Time Remux / Transcode & Quality Selector**
  - 自动检测 FFmpeg 与 Intel VA-API 核显硬件加速（支持 `h264_vaapi` + `scale_vaapi` 全硬件链路及 `libx264` 软编兜底）。
  - **智能解码规则**：**4K 以下分辨率默认原分辨率直接串流**（不走路由解压，零路由负载）；**4K 及以上默认路由硬解压缩至 1080p 播放**；播放中随时可一键在「直接串流 / 路由硬解」与 `1080p` / `720p` / `480p` / `原画转封装` 间切换并保持当前进度。
- **极致轻量 · Tiny Footprint**
  - 零外部 Rust Crate 依赖，纯标准库静态 musl 单文件（约 **700 KB**），运行内存约 **5 MB**（3 万+ 文件实测）。

---

## 快速安装 · Installation

### 方式 1：OpenWrt / iStoreOS `.ipk` 插件包（推荐）

从 [Releases](https://github.com/0xWarrenRex/quietfm/releases) 下载对应架构的 `.ipk` 包（`x86_64` 或 `aarch64_generic`）：

```sh
opkg install quietfm_0.1.0-1_x86_64.ipk
```

安装后会自动注册并启动 `/etc/init.d/quietfm`（监听 `:8090`，根目录 `/mnt`）以及热插拔钩子 `/etc/hotplug.d/block/96-quietfm-sync`。

卸载：

```sh
opkg remove quietfm
```

### 方式 2：便携压缩包（OpenWrt / 通用 Linux）

```sh
tar -xzf quietfm-v0.1.0-linux-x86_64-musl.tar.gz
cd quietfm-v0.1.0-linux-x86_64-musl
sh install.sh
```

打开浏览器访问 `http://<设备IP>:8090`。

---

## 命令行参数 · CLI Usage

```sh
quietfm [--root DIR] [--bind ADDR:PORT] [--manifest FILE] [--quiet|--verbose] [--sync-on-start]
```

| 参数 | 默认值 | 说明 |
|---|---|---|
| `--root` | `/mnt` | 托管根目录（`/mnt` 自动聚合多硬盘，也可指定单一路径） |
| `--bind` | `0.0.0.0:8090` | HTTP 监听地址与端口 |
| `--manifest` | `/root/quietfm/manifest.tsv` | Merkle Hash 清单持久化路径 |
| `--quiet` / `--verbose` | `--quiet` | 静默运行（无冗余访问日志） |
| `--idle-secs` | `30` | 无连接空闲多少秒后自动启动后台视频封面预生成 |
| `--thumb-max-mb` | `250` | 路由 SSD 视频封面缓存上限（MB），`0` 或 `--no-idle-thumbs` 关闭 |
| `--sync-on-start` | 关闭 | 启动时若已有清单则直接加载不查盘；加此参数强制启动增量校验 |

---

## HTTP API

| 接口 | 说明 |
|---|---|
| `GET /api/status` | 服务状态、硬盘数、全局递归统计与根 Merkle Hash |
| `GET /api/list?path=<rel>` | 列出目录内容、每层递归统计、挂载信息与 Hash |
| `GET /api/search?q=<kw>&kind=<type>&path=<scope>&limit=300` | 纯内存多关键词全盘秒搜（`0` 查盘） |
| `GET /api/raw?path=<rel>[&download=1]` | 文件流式传输（支持 `Range` 原画拖动）与下载 |
| `GET /api/video/info?path=<rel>` | 探测视频分辨率、时长、编码及可用硬件转码引擎 |
| `GET /api/video/thumb?path=<rel>` | 按需提取视频封面缩略图（SSD 持久化缓存，命中 0 查数据盘） |
| `GET /api/video/frame?path=<rel>&t=<sec>&w=240` | 拖拽进度条实时预览抽帧（内存 LRU 缓存） |
| `GET /api/video/stream?path=<rel>&q=1080p\|720p\|480p\|remux&t=<sec>` | 实时转码/转封装 fMP4 视频流（零临时文件） |
| `POST /api/video/hls/start` / `POST /api/video/hls/stop` | 启动/停止内存盘 HLS 转码会话（适配 iPhone/Safari） |
| `POST /api/sync` | 触发同步：`{"mode":"fast"|"deep","path":"","async":"0"|"1"}` |
| `POST /api/mkdir` | 新建目录：`{"parent":"sda1","name":"new_dir"}` |
| `POST /api/rename` | 重命名：`{"path":"sda1/a","new_name":"b"}` |
| `POST /api/move` | 移动（支持跨盘）：`{"src":"sda1/a","dst_dir":"sdb1/dir"}` |
| `POST /api/delete` | 删除（受挂载点保护）：`{"path":"sda1/a"}` |

---

## 从源码构建（脱敏发布） · Build from Source

本项目遵循 [PRIVACY_SANITIZATION.md](PRIVACY_SANITIZATION.md)，所有发布二进制均启用 `strip = true` 与路径重映射，并在打包前运行自动脱敏校验。

- **Windows（交叉编译 Linux x86_64 musl + 打包 `.ipk` / `.tar.gz`）**：
  ```powershell
  powershell -ExecutionPolicy Bypass -File .\scripts\build-release.ps1 -Version 0.1.0
  ```
- **Linux / macOS**：
  ```bash
  ./scripts/build-release.sh 0.1.0 x86_64-unknown-linux-musl x86_64 x86_64
  ```

---

## License

[MIT](LICENSE)
