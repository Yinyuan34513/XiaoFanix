# XiaoFanix（小梵桌宠的独立分支）

XiaoFanix 是「小梵桌宠（[ZXC668293/XiaoFan-Pet](https://github.com/ZXC668293/XiaoFan-Pet)）」的独立分支，把 Linux 桌面版从 Electron 换成 **Tauri v2**（Rust + 系统 WebKitGTK）重写，目标是显著缩小安装包和运行时体积，同时保持原有桌面行为。

- 本分支**不合并回上游**，也不向上游提 PR；上游的原作者署名、版权与 GPL-3.0 许可完整保留（见 `LICENSE`、`COPYRIGHT.md`）。
- 桌面外壳在 [`src-tauri/`](src-tauri/)，复用的是同一套离线播放器（`desktop/roam/player.mjs` 等）和同一批素材（`assets/`）。
- 素材与播放器由 Rust 侧打包成单个 XFPK 归档（独立索引 + 每素材独立 zstd + 偏移表），运行时按需多线程解压并进入 64 MiB LRU 缓存。
- 配置由 Rust 侧 `ConfigStore` 管理（惰性读盘、校验归一化、350 ms 去抖原子写）；设置窗口与托盘菜单均惰性加载：设置页只在点「设置…」时创建并即时从归档解压，托盘菜单在首帧后构建、刷新去抖。
- 架构、与 Electron 版的差异、XFPK 格式、构建与自测范围见 [docs/xiaofanix-tauri.md](docs/xiaofanix-tauri.md)。

> 本作品使用了「小梵桌宠」的内容 · <https://github.com/ZXC668293/XiaoFan-Pet>