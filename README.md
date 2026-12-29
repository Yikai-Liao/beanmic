# beanmic

将**安克 AI 录音豆（Anker soundcore Work / D3200，含国内飞书版）**变成 Linux 原生 **PipeWire 48 kHz 虚拟麦克风**，附带纯 D-Bus 系统托盘图标（SNI，零 GTK/Qt/Electron 依赖），供 Vibe Coding 语音输入、会议软件或本地 ASR 使用。

## 核心特性

- **单二进制 Rust 常驻进程**：零 Python、零 GC 抖动、纯 Rust `zbus` 直连 BlueZ 系统总线，动态加载系统 `libopus.so.0`。
- **48 kHz 全频带（64 kbps）单声道 Opus 实时流**：通过 PipeWire `module-pipe-source` 暴露为原生系统麦克风，**不降级你电脑的蓝牙 A2DP 耳机/音箱音质**。
- **默认自动按需唤醒（热会话 + 省电兼顾）**：平时豆子保持微安级 BLE 待机，只要任意应用（如 `fcitx5-vinput` 按 `Alt+S`、腾讯会议开麦、飞书会议、Chrome 等）开始采集 `BeanMic (soundcore Work)`，自动远程唤醒豆子推流；活跃期保持热态（每次 `Alt+S` **0 ms 延迟、不吞首字**），连续空置 `--idle-stop-secs`（默认 180 秒 / 3 分钟）无任何应用用麦后自动停录回待机并清理临时录音。
- **纯 D-Bus 系统托盘（SNI / `ksni`）**：原生显示在 Waybar / Mandara Shell / KDE / GNOME（AppIndicator）顶栏，图标颜色区分状态（灰=搜索/断开、绿=已连按需待机、红=收音推流中），菜单支持查看电量/固件、切换**自动按需唤醒**、随时切换**设为系统默认麦克风**、常驻模式或手动启停收音。
- **抗 BLE 随机地址轮换**：通过厂商广播内稳定 MAC（`--mac`）锁定你自己的豆子，旁边有同事的同款设备也不会连错。
- **不破坏手机飞书绑定**：实测固件 `04.92` 免认证直通；若为 `05.00+` 固件，支持读取 `$BEANMIC_AUTH_FILE` 或 `~/.local/share/beanmic/d3200-auth.json` 完成 `0B/8B` 连接认证。
- **安全自动清理临时录音**：仅自动删除本次明确新建（`1A/06` 通知且时长匹配）的短录音，绝不误删既有录音。

## 运行依赖（Linux）

- PipeWire（含 `pactl`、`module-pipe-source`）
- BlueZ（蓝牙已开启，且手机飞书 / Soundcore App 已断开对该豆子的 BLE 占用）
- 系统 `libopus.so.0`（大多数 Linux 桌面已预装）
- 可选：`parecord`（仅 `test-live` 端到端自测回采使用）

## 编译

纯 Rust 依赖，无需 `libdbus-dev` 或 `libopus-dev`：

```bash
cargo build --release
# 二进制位于 target/release/beanmic
```

## 快速上手

```bash
# 1. 扫描并查看设备稳定 MAC（adv_mac）、固件版本与电量
beanmic probe

# 2. 端到端真机自测（BLE -> 解密 -> Opus 解码 -> PipeWire 虚拟麦 -> 回采验音 -> 清理测试录音）
beanmic test-live --mac <YOUR_BEAN_MAC> --seconds 3

# 3. 常驻外置麦模式（推荐用于 Vibe Coding：零冷启动延迟，自动设为默认麦并在退出时还原）
beanmic run --mac <YOUR_BEAN_MAC> --always-on --set-default

# 4. 实体按键模式（按豆子开始/结束收音，可挂桌面钩子脚本）
beanmic run --mac <YOUR_BEAN_MAC> --set-default \
  --on-start-cmd 'notify-send "BeanMic" "开始收音"' \
  --on-stop-cmd  'notify-send "BeanMic" "停止收音"'
```

状态 JSON 会原子写入 `~/.cache/beanmic-linux/status.json`，可供自定义顶栏脚本读取。如果不需要托盘图标，加 `--no-tray` 即可。

## Vibe Coding 推荐搭配（Hyprland / Wayland）

将输入设备设为 `BeanMic (soundcore Work)`（或启动时带 `--set-default`）后，直接配合任意 Linux 语音听写工具：

- **中英混说写代码**：`CapsWriter-Offline`（后端 FunASR SenseVoice / Paraformer + 代码热词表 + 可选 LLM 润色）。
- **轻量 Push-to-Talk**：`Handy` / `voxtype` / `hyprwhspr`（搭配 `whisper.cpp` 或 `faster-whisper`），上屏用 `wl-copy` + `ydotool` / `wtype`。

## 致谢与协议

底层 D3200 BLE 协议、加解密与安全删除策略移植自 [forrestchang/beanmic](https://github.com/forrestchang/beanmic)（`OpenBeanKit`），原始协议逆向参考 [imraywang/openbean](https://github.com/imraywang/openbean) 与 [tacshi/Soundcore](https://github.com/tacshi/Soundcore)。

采用 [Apache License 2.0](LICENSE) 开源。
