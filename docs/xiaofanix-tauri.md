# XiaoFanix：Tauri v2 桌面外壳说明

XiaoFanix 用 Tauri v2（Rust 后端 + 系统 WebKitGTK 渲染）替换了 Electron 桌面外壳。播放器、动作数据、立绘片段与托盘菜单沿用「小梵桌宠」`linux-dev` 分支（基线 `6e44df0`）的同一套内容，因此外观与交互与原版一致；体积则从 Electron 的「自带一整个 Chromium 与 Node」变成「一个 Rust 可执行文件 + 系统自带的 WebKitGTK 运行库 + 同一批素材」。

## 1. 体积

| 产物 | Electron 版（linux-dev `6e44df0` 构建） | XiaoFanix（Tauri v2） | 变化 |
|---|---:|---:|---:|
| `.deb` | 239.4 MB（239,383,822 B） | **144.4 MB**（144,438,424 B） | −94.9 MB（−39.6%） |
| AppImage | 267.5 MB（267,500,024 B） | **223.1 MB**（223,144,440 B） | −44.4 MB（−16.6%） |
| 主程序 | Electron 二进制 + 运行时约 235 MB | `xiaofanix` 二进制 **6.65 MB**（Rust + 系统 WebKitGTK） | 运行时改为调用系统库 |

- 解压后 deb 安装体积（`Installed-Size`）约 148 MB，其中 139 MB 是 `usr/lib/XiaoFanix/` 下的素材与播放器（135 MB 素材 + 3.6 MB `player.js` 等）。
- AppImage 体积比 deb 多出的约 79 MB 是打包进去的 WebKitGTK/GTK/GStreamer 运行库（`bundleMediaFramework: false`，不重复打包整套媒体插件）。AppImage 运行时会把系统 GStreamer 插件目录补进 `GST_PLUGIN_*` 搜索路径，因此宿主需要装有 WebKitGTK 对应的 GStreamer 插件（base/good/bad/libav，deb 已用 `Depends` 声明）；缺少时页面能开，但视频无法解码。

素材（`assets/clips/*.webm` 约 84.8 MB、`assets/clips/frames/*.webp` 约 50 MB，合计约 135 MB）是内容本身，任何外壳都要带，不能靠换框架消掉；能省的是 Electron 自带的运行时部分。

## 2. 架构

```
xiaofanix (src-tauri/src/main.rs)
 ├─ 主窗口 "main"   254×410 透明无边框置顶窗口，加载 pet.html + player.js
 ├─ 子窗口 "invite" 爱心邀请（失焦即关，尺寸随工作区）
 ├─ 子窗口 "choose" 选落脚点（铺满工作区，15 s 超时取消）
 ├─ 托盘图标 + 菜单（小梵剧场 13 个动作、邀请、选落脚点、模式、尺寸、开关项、叫回、退出）
 ├─ 注入脚本（initialization_script）
 │   ├─ shim/roam.js    把 window.roam（原 Electron preload 接口）映射到 Tauri 命令/事件
 │   ├─ shim/invite.js  window.answer(v) → roam_answer
 │   └─ shim/choose.js  点击/按 Esc → roam_picked(x, y)
 └─ 资源根目录：XIAOFANIX_ROOT → 资源目录 → 可执行文件旁 ../lib/xiaofanix → ../share/xiaofanix → 开发目录 .build/release
```

- **桥接**：`window.roam` 的 `init / ready / status / place / hit / pick / invite / menu / receive` 映射到 11 个 `#[tauri::command]`（`roam_init`、`roam_status`、`roam_place`、`roam_hit`、`roam_pick`、`roam_invite`、`roam_menu`、`roam_answer`、`roam_picked`、`roam_ready`、`roam_debug`）；主进程 → 渲染端统一走一个 Tauri 事件 `roam`，载荷为 `[key, payload]`（`config / hit / idleTime / answer / level / react / drop / mode / dialogues / go / home / act / turnNow / choose / resume` 等）。
- **窗口几何**：`MARGIN=78`、`GROUND=1315`、`STAGE=1440`；窗口宽 `w`、高 `w + 2×MARGIN`，锚点（脚底坐标）经 `place_at_anchor` 换算为窗口左上角；`bound()` 负责把锚点夹在工作区内。
- **点击穿透**：渲染端按轮廓掩码判定光标是否落在小梵身上，回传 `roam_hit(bool)`，Rust 侧调用 `WebviewWindow::set_ignore_cursor_events(!hit)`（tao 在 Linux 上即 GTK `input_shape_combine_region`）；后台 36 ms 轮询光标并下发 `hit` 坐标（含 margin 偏移）。
- **空闲睡眠**：1.6 s 轮询 X11 ScreenSaver 扩展（`x11rb`）的空闲秒数，≥180 s 或刚苏醒（<4 s）时下发 `idleTime`。
- **设置**：写入 `$XDG_CONFIG_HOME/xiaofanix/preferences.json`（`--roam-check` 用 `xiaofanix-check` 目录，互不干扰），键与原 Electron 版一致（`w / volume / dialogues / react / autoSleep / intro / onTop / mode / at`）。
- **单实例**：`tauri-plugin-single-instance`，第二次启动会把已隐藏的窗口「叫回」。
- **Wayland**：有 `DISPLAY` 时强制 `GDK_BACKEND=x11` 走 XWayland 以保持窗口定位与点击穿透；无 `DISPLAY` 或 `--fan-wayland` 时退回 1120×760 的普通窗口加载 `preview.html`（应用内预览模式）。

## 3. 与 Electron 版不同的实现细节

1. **页面与媒体改由本机回环 HTTP 提供（`http://127.0.0.1:<随机端口>`）**。
   WebKitGTK 的 GStreamer 媒体管线只认 http(s)/file：实测从自定义协议 `xiaofan://`、`blob:` URL、`file://`（跨源）加载 `<video>` 都会 `MEDIA_ERR_SRC_NOT_SUPPORTED`。因此 Rust 起一个只监听 `127.0.0.1` 的小型 HTTP 服务（只读资源根目录，支持 Range），页面、脚本与 `clips/` 媒体全部同源加载，CSP 保持上游原样（`'self'` 即可匹配）。
   因为页面不再是 Tauri 默认协议来源，`src-tauri/build.rs` 用 `AppManifest` 为 11 个命令生成 `allow-roam-*` 权限，`capabilities/default.json` 的 `remote.urls` 允许 `http://127.0.0.1:*`；IPC 走 `window.ipc.postMessage` 回退通道。
2. **默认启用 GStreamer playbin3（`WEBKIT_GST_USE_PLAYBIN3=1`）**。
   WebKitGTK 2.50.4 默认路径下，带 alpha 通道的 VP9 WebM 经 http 播放会卡在第 4 帧左右（`codec-alpha=true`；同文件 `file://` 播放正常，无 alpha 的 VP9/VP8 http 播放也正常），切到 playbin3 后正常实时播放。`main()` 在 Linux 上默认设置该环境变量（用户已有设置时不覆盖）。
3. **壳层构建目标拆分**：`node tools/build.mjs --tauri` 只产出 6 个引导文件到 `.build/tauri/`（`pet.html / player.js / invite.html / invite.js / preview.html / icon.png`，共约 3.6 MB）供 Tauri 嵌入；135 MB 素材由 `tauri.conf.json` 的 `bundle.resources` 作为普通文件随包安装到 `usr/lib/xiaofanix/`，运行时按上述资源根目录查找。Electron 版的原构建命令保留不变。
4. **播放器只加了一处调试输出**：`desktop/roam/player.mjs` 在 `<video>` 的 `error` 事件里多打一行 `native.debug(...)`（经 `roam_debug` 输出到 stderr），其余播放逻辑未改。
5. **托盘 / 菜单 / 窗口** 全部用 Tauri 原生 API 重写（`TrayIconBuilder`、`Menu`、`WebviewWindowBuilder`），菜单项 ID 与语义沿用 Electron 版：`act:<key>`（look/toast/剧场动作/yawn/nap/sleep/wake/entry/lift/tipsy/heart/call/smile/poke/shush/jealous/point/bye/tour/demo/turn/sip/pat）、`invite`、`select`、`home`、`turnNow`、`toggle:{autoSleep,dialogues,react,intro,onTop}`、`mode:{rail,free,off}`、`size:{192,254,344}`、`recall`、`quit`。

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
node tools/build.mjs --release   # 产出 .build/release（播放器 + 素材副本，运行期资源根）
node tools/build.mjs --tauri     # 产出 .build/tauri（嵌入用轻量页）
npx tauri build                  # 生成 deb 与 AppImage（beforeBuildCommand 已串起上面两条）
```

运行期依赖：系统需有 `libwebkit2gtk-4.1-0`（deb 已声明 `Depends`）与上述 GStreamer 插件（WebKit 播放 VP9 alpha 视频用）。

## 5. 自测（`--roam-check`，精简版）

```sh
XIAOFANIX_ROOT=.build/release xvfb-run -a -s "-screen 0 1600x900x24" ./xiaofanix --roam-check
```

判定顺序（全部通过才打印 `TAURI ROAM PASS` 并退出码 0，否则 110 s 超时或断言失败退出码 1）：

1. `ENTRY`：出现标签「落地问候」，随后回到「待机」；
2. `LOOK`：下发 `act=look`，出现「歪头回应」并回到「待机」；
3. `WALK`：下发 `act=demo`，出现「步行 · 向右 · 走动」，随后 `turnNow` 转为「步行 · 向左 · 走动」，最后回到「待机」；
4. `HIT`：在窗口内脸部坐标发 `hit`，`can_hit` 应为真；在透明角 (0,0) 发 `hit`，`can_hit` 应为假；
5. `INVITE`：调用 `invite()` 创建「invite」窗口，600 ms 后关闭，等待 `invitation` 复位。

**未覆盖**（相对 Electron 版全量自测的差距，需真实桌面人工确认）：选落脚点窗口（`select`/`roam_picked` 落点）、拖动与双击/长按、空闲自动睡眠、托盘图标点击与菜单弹出、真实合成器下的点击穿透与视觉透明/阴影、音频/语音、Wayland 降级模式。Xvfb 无合成器时透明窗口截图可能全黑，不代表渲染失败。

## 6. 许可与署名

- 代码沿用 GNU GPLv3（见 `LICENSE`），原作者署名与 `COPYRIGHT.md` 保留；本分支新增 `src-tauri/`、`tools/build.mjs` 的 `--tauri` 分支、`XIAOFANIX.md` 与本文件。
- 内容素材来自「小梵桌宠」· <https://github.com/ZXC668293/XiaoFan-Pet>