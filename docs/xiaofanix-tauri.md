# XiaoFanix：Tauri v2 桌面外壳说明

XiaoFanix 用 Tauri v2（Rust 后端 + 系统 WebKitGTK 渲染）替换了 Electron 桌面外壳。播放器、动作数据、立绘片段与托盘菜单沿用「小梵桌宠」`linux-dev` 分支（基线 `6e44df0`）的同一套内容，因此外观与交互与原版一致；体积则从 Electron 的「自带一整个 Chromium 与 Node」变成「一个 Rust 可执行文件 + 系统自带的 WebKitGTK 运行库 + 同一批素材」。

## 1. 体积

| 产物 | Electron 版（linux-dev `6e44df0` 构建） | XiaoFanix（Tauri v2） | 变化 |
|---|---:|---:|---:|
| `.deb` | 239.4 MB（239,383,822 B） | **144.82 MB**（144,819,230 B） | −94.6 MB（−39.5%） |
| AppImage | 267.5 MB（267,500,024 B） | **223.50 MB**（223,496,696 B） | −44.0 MB（−16.5%） |
| 主程序 | Electron 二进制 + 运行时约 235 MB | `xiaofanix` 二进制 **6.97 MB**（6,966,144 B；Rust + 系统 WebKitGTK + zstd） | 运行时改为调用系统库 |

- 解压后 deb 安装体积约 148 MB：`usr/lib/XiaoFanix/` 下只剩 **1 个** `xiaofanix.xfpk`（141,097,121 B = 134.56 MiB，191 个条目，索引 10,568 B）；它把 137.80 MiB 的素材与播放器按每素材独立 zstd 压缩后装进一个归档（32 个素材压小（含按需加载的 `settings.html/js`）、159 个已压缩媒体（webm/webp）zstd 后反而变大，原样存储并保留 CRC 与偏移）。
- 与加入 XFPK 前的散文件 Tauri 包（deb 144.4 MB / AppImage 223.1 MB）相比，包体没有变小（deb 自身已用 xz 整体压缩，归档内的 zstd 帧无法被二次压缩，二进制因链接 zstd 多约 0.24 MB）；换来的是单文件资源、按需解压与更快启动（见 §3.5）。与加入配置系统前的上一版 XFPK 包（deb 144,796,146 B / AppImage 223,472,120 B）相比本版 +23 KB / +25 KB，主程序 +81 KB（配置模块与设置页资源）。
- AppImage 体积比 deb 多出的约 79 MB 是打包进去的 WebKitGTK/GTK/GStreamer 运行库（`bundleMediaFramework: false`，不重复打包整套媒体插件）。AppImage 运行时会把系统 GStreamer 插件目录补进 `GST_PLUGIN_*` 搜索路径，因此宿主需要装有 WebKitGTK 对应的 GStreamer 插件（base/good/bad/libav，deb 已用 `Depends` 声明）；缺少时页面能开，但视频无法解码。

素材（`assets/clips/*.webm` 约 84.8 MB、`assets/clips/frames/*.webp` 约 50 MB，合计约 135 MB）是内容本身，任何外壳都要带，不能靠换框架消掉；能省的是 Electron 自带的运行时部分。

## 2. 架构

```
xiaofanix (src-tauri/src/main.rs)
 ├─ 主窗口 "main"   254×410 透明无边框置顶窗口，加载 pet.html + player.js
 ├─ 子窗口 "invite" 爱心邀请（失焦即关，尺寸随工作区）
 ├─ 子窗口 "choose" 选落脚点（铺满工作区，15 s 超时取消）
 ├─ 子窗口 "settings" 设置（惰性：只在点「设置…」时创建，页面按需从归档解压）
 ├─ 托盘图标 + 菜单（小梵剧场 13 个动作、邀请、选落脚点、模式、尺寸、开关项、设置…、叫回、退出；首帧后延迟构建）
 ├─ 配置系统（src-tauri/src/config.rs）：ConfigStore 惰性读盘 + 校验归一化 + 350 ms 去抖原子写
 ├─ 注入脚本（initialization_script）
 │   ├─ shim/roam.js    把 window.roam（原 Electron preload 接口）映射到 Tauri 命令/事件
 │   ├─ shim/invite.js  window.answer(v) → roam_answer
 │   └─ shim/choose.js  点击/按 Esc → roam_picked(x, y)
 └─ 资源来源：XIAOFANIX_ROOT → 安装资源目录 xiaofanix.xfpk → 可执行文件旁 ../lib/XiaoFanix/xiaofanix.xfpk → 开发目录 .build/xiaofanix.xfpk →（回退）散文件目录 .build/release
```

- **桥接**：`window.roam` 的 `init / ready / status / place / hit / pick / invite / menu / receive` 映射到 11 个 `#[tauri::command]`（`roam_init`、`roam_status`、`roam_place`、`roam_hit`、`roam_pick`、`roam_invite`、`roam_menu`、`roam_answer`、`roam_picked`、`roam_ready`、`roam_debug`），另有设置窗口专用的 `roam_config_get`、`roam_config_set`（只接受 `label=="settings"` 的调用方）；主进程 → 渲染端统一走一个 Tauri 事件 `roam`，载荷为 `[key, payload]`（`config / hit / idleTime / answer / level / react / drop / mode / dialogues / go / home / act / turnNow / choose / resume` 等）。
- **窗口几何**：`MARGIN=78`、`GROUND=1315`、`STAGE=1440`；窗口宽 `w`、高 `w + 2×MARGIN`，锚点（脚底坐标）经 `place_at_anchor` 换算为窗口左上角；`bound()` 负责把锚点夹在工作区内。
- **点击穿透**：渲染端按轮廓掩码判定光标是否落在小梵身上，回传 `roam_hit(bool)`，Rust 侧调用 `WebviewWindow::set_ignore_cursor_events(!hit)`（tao 在 Linux 上即 GTK `input_shape_combine_region`）；后台 36 ms 轮询光标并下发 `hit` 坐标（含 margin 偏移）。
- **空闲睡眠**：1.6 s 轮询 X11 ScreenSaver 扩展（`x11rb`）的空闲秒数，≥180 s 或刚苏醒（<4 s）时下发 `idleTime`。
- **设置**：`src-tauri/src/config.rs` 的 `ConfigStore` 管理 `$XDG_CONFIG_HOME/xiaofanix/preferences.json`（`--roam-check` 用 `xiaofanix-check` 目录且只驻留内存，互不干扰），键与原 Electron 版完全一致（`w / volume / dialogues / react / autoSleep / intro / onTop / mode / at`）。读取是惰性的（首次 `get()` 才读盘），缺失/多余/非法字段回退默认值或归一化；写入只改内存并标脏，后台线程等待 350 ms 静默后把整份配置原子写到 `preferences.json.tmp` 再 rename，退出前 `flush()` 兜底。
- **惰性加载界面**：托盘图标与完整菜单在首帧后 180 ms 才在主线程构建，后续菜单刷新走 250 ms 去抖；设置窗口（420×700，`settings.html` + `settings.js`）只在菜单「设置…」被点时创建，页面不在启动预取列表里，首次打开才从 XFPK 归档按需解压。
- **单实例**：`tauri-plugin-single-instance`，第二次启动会把已隐藏的窗口「叫回」。
- **Wayland**：有 `DISPLAY` 时强制 `GDK_BACKEND=x11` 走 XWayland 以保持窗口定位与点击穿透；无 `DISPLAY` 或 `--fan-wayland` 时退回 1120×760 的普通窗口加载 `preview.html`（应用内预览模式）。

## 3. 与 Electron 版不同的实现细节

1. **页面与媒体改由本机回环 HTTP 提供（`http://127.0.0.1:<随机端口>`）**。
   WebKitGTK 的 GStreamer 媒体管线只认 http(s)/file：实测从自定义协议 `xiaofan://`、`blob:` URL、`file://`（跨源）加载 `<video>` 都会 `MEDIA_ERR_SRC_NOT_SUPPORTED`。因此 Rust 起一个只监听 `127.0.0.1` 的小型 HTTP 服务（只读资源根目录，支持 Range），页面、脚本与 `clips/` 媒体全部同源加载，CSP 保持上游原样（`'self'` 即可匹配）。
   因为页面不再是 Tauri 默认协议来源，`src-tauri/build.rs` 用 `AppManifest` 为 13 个命令生成 `allow-roam-*` 权限，`capabilities/default.json` 的 `remote.urls` 允许 `http://127.0.0.1:*`；IPC 走 `window.ipc.postMessage` 回退通道。
2. **默认启用 GStreamer playbin3（`WEBKIT_GST_USE_PLAYBIN3=1`）**。
   WebKitGTK 2.50.4 默认路径下，带 alpha 通道的 VP9 WebM 经 http 播放会卡在第 4 帧左右（`codec-alpha=true`；同文件 `file://` 播放正常，无 alpha 的 VP9/VP8 http 播放也正常），切到 playbin3 后正常实时播放。`main()` 在 Linux 上默认设置该环境变量（用户已有设置时不覆盖）。
3. **壳层构建目标拆分**：`node tools/build.mjs --tauri` 产出引导页到 `.build/tauri/` 供 Tauri 嵌入；素材与这些引导页一起由 Rust 打包器 `xfpack` 打成单个 `.build/xiaofanix.xfpk`，`tauri.conf.json` 的 `bundle.resources` 只分发这一个文件到 `usr/lib/XiaoFanix/xiaofanix.xfpk`。Electron 版的原构建命令保留不变。
4. **播放器只加了一处调试输出**：`desktop/roam/player.mjs` 在 `<video>` 的 `error` 事件里多打一行 `native.debug(...)`（经 `roam_debug` 输出到 stderr），其余播放逻辑未改。
5. **XFPK 资源归档（Rust 侧实现，`src-tauri/src/xfpk.rs` + `store.rs` + `bin/xfpack.rs`）**：
   - 格式：32 B 文件头（magic `XFPKv1`、索引偏移/长度）→ 索引（条目数 + 每条的路径、flags、CRC-32、`raw_len`、`comp_len`、`data_offset`）→ 按 8 字节对齐的数据区。每个素材单独一块、单独 zstd 压缩（文本类 html/js 用 level 19，媒体用 level 3；压不小的媒体原样存），不依赖任何整包解压。
   - 打包：`xfpack` 用多线程并行压缩并生成偏移表；`xfpack list` 列出索引，`xfpack verify --threads N` 多线程全量解压并校验 CRC（本机 2 vCPU：4 线程 73 ms / 1 线程 85 ms 解完 137.79 MiB）。`beforeBuildCommand` 会自动执行 `cargo build --release --bin xfpack` 并重打归档。
   - 运行时：启动只读索引（约 10 KB）；HTTP 服务收到素材请求后由 2–4 个解压线程组成的线程池按偏移 `pread` + zstd 解压（同一素材的并发请求合并为一次，single-flight），结果进入 64 MiB LRU 缓存（`XIAOFANIX_CACHE_MB` 可调）；`Range` 请求直接在解压后的内存切片上返回 206。线程池个数 = `available_parallelism` 夹到 2–4。
   - 启动预取：`pet.html / player.js / invite.* / choose.html / icon.png / clips/30-Entry.webm / clips/idle.webm` 在 GTK/WebKit 初始化期间由解压线程提前解码，窗口首批请求命中缓存（调试日志里 0.0 ms）。
   - 实测（Xvfb，`--roam-check` 进程启动 → 渲染端首次报「落地问候」）：散文件旧版中位 1.199 s（4 次）→ XFPK + 预取版中位 0.817 s（6 次，另 1 次冷启动 1.40 s）；两组测量跨了系统的多次重启，存在环境噪声，量级仅供参考。已安装 deb 与 AppImage 的 `--roam-check` 均 `TAURI ROAM PASS`。
6. **托盘 / 菜单 / 窗口** 全部用 Tauri 原生 API 重写（`TrayIconBuilder`、`Menu`、`WebviewWindowBuilder`），菜单项 ID 与语义沿用 Electron 版：`act:<key>`（look/toast/剧场动作/yawn/nap/sleep/wake/entry/lift/tipsy/heart/call/smile/poke/shush/jealous/point/bye/tour/demo/turn/sip/pat）、`invite`、`select`、`home`、`turnNow`、`toggle:{autoSleep,dialogues,react,intro,onTop}`、`mode:{rail,free,off}`、`size:{192,254,344}`、`recall`、`quit`，并新增 `settings`（打开设置窗口）。
7. **配置系统 + 界面惰性加载（Rust 侧）**：
   - **ConfigStore（`config.rs`）**：`new()` 不碰磁盘；第一次 `get()` 才读 `preferences.json`，JSON 解析失败/缺字段/越界值一律归一化（`w∈{192,254,344}`、`volume∈{0,35,65,100}`、`mode∈{off,free,rail}`、`at` 必须是有限数）；`update()/set()` 仅更新内存并标脏，后台线程 `xf-config-save` 在最后一次改动 350 ms 后合并写入 `preferences.json.tmp` 并原子 rename；`quit()` 时同步 `flush()`。单元测试 `cargo test --lib config::tests` 3 项通过（默认值/归一化、部分 JSON 缺省、惰性读+去抖合并写+非持久模式）。
   - **托盘延迟与去抖**：setup 里不再同步 `build_menu`，改为 180 ms 后经 `run_on_main_thread` 调用 `create_tray()` 构建图标与菜单；`remember()/configure()/on_menu()/roam_status()` 触发的菜单刷新统一走 `queue_tray_sync()`（250 ms 去抖 + 主线程，`AtomicBool` 合并请求）。
   - **设置窗口按需创建**：托盘「设置…」→ `open_settings()`；已存在则 `show()+set_focus()`，不存在才 `WebviewWindowBuilder("settings", page("settings.html"))` 创建 420×700 窗口，关闭即销毁。`settings.html/js` 不加入启动预取，也不在 `--roam-check` 阶段提前加载；实测首次打开由 XFPK 归档按需解压 `settings.html` 7327→2482 B（0.4 ms）与 `settings.js` 1823→785 B（1.6 ms），且只发生在点开设置窗口之后（启动阶段与预取列表均不含它们）。页面自带 CSP `default-src 'self'`，无内联脚本。
   - **设置页交互**：`settings.js` 经 IPC `roam_config_get` 读初值、`roam_config_set({patch})` 逐项提交；Rust 端校验后立即作用于主窗口（`dialogues/react` 事件、关闭气泡时补 `shush`、`autoSleep=false` 发 `idleTime=0`、`mode` 事件、`onTop` 置顶、`w` 触发 `configure()` 重新定位），并经 `ConfigStore` 去抖落盘。Xvfb 下用 xdotool 点击「显示对话气泡」开关实测：`[renderer] settings:saved {"dialogues":false,...}`；真实启动（非自测）约 9 s 后已生成 `preferences.json`，手写 `w=344` 配置再次启动时窗口宽度实测 344（高 500）。

## 4. 构建

依赖（Ubuntu 22.04 / Debian 12 系）：

```sh
sudo apt-get install -y pkg-config libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev \
  librsvg2-dev libxdo-dev libssl-dev libsoup-3.0-dev libjavascriptcoregtk-4.1-dev \
  gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly \
  gstreamer1.0-libav gstreamer1.0-gl gstreamer1.0-gtk3
# Rust stable（rustup）+ Node 22；Tauri CLI 2：
npm i @tauri-apps/cli@^2
npm ci --ignore-scripts
node tools/build.mjs --release   # 产出 .build/release（播放器 + 素材副本，xfpack 的输入）
node tools/build.mjs --tauri     # 产出 .build/tauri（嵌入用轻量页）
npx tauri build                  # 生成 deb 与 AppImage（beforeBuildCommand 自动：上面两条 + 编译 xfpack + 打 .build/xiaofanix.xfpk）

# 手动使用归档工具：
cargo run --release --bin xfpack --manifest-path src-tauri/Cargo.toml -- .build/release .build/xiaofanix.xfpk --threads 4
src-tauri/target/release/xfpack list .build/xiaofanix.xfpk
src-tauri/target/release/xfpack verify .build/xiaofanix.xfpk --threads 4
```

运行期依赖：系统需有 `libwebkit2gtk-4.1-0`（deb 已声明 `Depends`）与上述 GStreamer 插件（WebKit 播放 VP9 alpha 视频用）。

## 5. 自测（`--roam-check`，精简版）

```sh
XIAOFANIX_ROOT=.build/xiaofanix.xfpk xvfb-run -a -s "-screen 0 1600x900x24" ./xiaofanix --roam-check
```

判定顺序（全部通过才打印 `TAURI ROAM PASS` 并退出码 0，否则 110 s 超时或断言失败退出码 1）：

1. `ENTRY`：出现标签「落地问候」，随后回到「待机」；
2. `LOOK`：下发 `act=look`，出现「歪头回应」并回到「待机」；
3. `WALK`：下发 `act=demo`，出现「步行 · 向右 · 走动」，随后 `turnNow` 转为「步行 · 向左 · 走动」，最后回到「待机」；
4. `HIT`：在窗口内脸部坐标发 `hit`，`can_hit` 应为真；在透明角 (0,0) 发 `hit`，`can_hit` 应为假；
5. `INVITE`：调用 `invite()` 创建「invite」窗口，600 ms 后关闭，等待 `invitation` 复位。
6. `SETTINGS`：调用 `open_settings()` 惰性创建「settings」窗口，保持约 1.8 s（供页面从归档解压 `settings.html/js` 并调用 `roam_config_get`，`XIAOFANIX_DEBUG=1` 时可见 `[renderer] settings:loaded {...}`），再关闭并确认窗口销毁。

**未覆盖**（相对 Electron 版全量自测的差距，需真实桌面人工确认）：选落脚点窗口（`select`/`roam_picked` 落点）、拖动与双击/长按、空闲自动睡眠、托盘图标点击与菜单弹出（延迟创建的托盘在 Xvfb 无 StatusNotifier 宿主时不可见）、真实合成器下的点击穿透与视觉透明/阴影、音频/语音、Wayland 降级模式。Xvfb 无合成器时透明窗口截图可能全黑，不代表渲染失败。

## 6. 许可与署名

- 代码沿用 GNU GPLv3（见 `LICENSE`），原作者署名与 `COPYRIGHT.md` 保留；本分支新增 `src-tauri/`、`tools/build.mjs` 的 `--tauri` 分支、`XIAOFANIX.md` 与本文件。
- 内容素材来自「小梵桌宠」· <https://github.com/ZXC668293/XiaoFan-Pet>