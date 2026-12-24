# 桌面运行时（窗口 / 托盘 / 权限 / Autostart）

> 何时读：改窗口配置、改关闭/最小化行为、改托盘菜单、加新 invoke、加系统权限申请、改开机自启。
> 真相来源：`src-tauri/src/lib.rs`、`src-tauri/src/window.rs`、`src-tauri/tauri.conf.json`、`src-tauri/capabilities/`、`src/components/Layout.tsx`。本文只写源码读不出的取舍。

---

## 窗口与标题栏

- 主窗口 `titleBarStyle: "Overlay"` + `hiddenTitle: true`：macOS 红绿灯嵌入内容区左上角。
- 主窗口 `backgroundColor: "#000000"`：窗口创建即显示，前端加载完成前露出窗口底色而非 WKWebView 默认白底；取值对齐深色主题下 LoadingScreen 的 `bg-te-bg`（`.dark` 的 `--te-bg`），删掉会出现启动白闪。
- 实际启动尺寸由 `window.rs` 按主显示器 work area 自适应计算。work area 边界优先于静态最小尺寸：空间不足时运行时同步下调 minimum，避免窗口被最小高度顶出任务栏；窗口按 work area 的物理坐标居中，兼容任务栏停靠在左侧或顶部。
- **Windows 固定 100% UI 大小**：主窗口、悬浮条、Quick Panel 的设计尺寸按实际像素显示，页面缩放抵消显示器 DPI；切换 DPI 时保留用户调整后的实际窗口尺寸。不能关闭进程 DPI awareness，否则 Windows 会把整个窗口位图放大且模糊。tao 的 DPI 事件早于其自动 resize，尺寸还原必须从工作线程排入 UI 队列。macOS / Linux 继续使用 logical px。
- **全屏被全局禁用**：
  - `tauri.conf.json` 初始 `fullscreen: false`。
  - macOS 端 `macos_native.rs::disable_macos_fullscreen`（由 `lib.rs` 调用）清 `FullScreenPrimary` / 加 `FullScreenNone`，绿按钮降级为 zoom。
  - **不要**再加"进入全屏"菜单项或调 `set_fullscreen(true)`。

---

## 关闭流程（Rust 是唯一拦截入口）

- 拦截链：`WindowEvent::CloseRequested` + `RunEvent::ExitRequested` 双层兜底 → emit `openspeech://close-requested` → 前端读 `settings.closeBehavior`（`ASK / HIDE / QUIT`）决定。
- **不要**在前端用 `getCurrentWindow().onCloseRequested()` —— StrictMode 下时序不稳。
- 托盘菜单"退出"**直接** `app.exit(0)`，不走 close-requested（用户已明确选）。

---

## 单实例（single-instance）

- `tauri-plugin-single-instance` 守卫，**必须是 `Builder` 注册的第一个插件**——要在任何窗口创建前拦截第二个进程。
- 第二个实例启动即被掐，其 `argv/cwd` 通过回调转发给已运行实例；回调里走 `show_main_window` 把主窗拉到前台（含 macOS 切回 Regular / Dock 图标）。
- macOS `.app` 双击本就被 LaunchServices 防重，此插件主要兜 **CLI 直跑二进制 + Win/Linux** 的多开。

---

## macOS Cmd+Q 必须自建 App Menu 接管

- Tauri 2 在 macOS 下若无 `app.set_menu`，Cmd+Q 走 NSApp `terminate:` **绕过** Rust 与前端所有拦截直接退出。
- 在 `#[cfg(target_os="macos")]` 块里建含 `quit_app` accelerator 的 App Menu，由菜单系统接管后再 emit close-requested。
- Edit / Window 子菜单同步补全。

---

## listen 订阅必须 cancelled flag + unsub()

- `useEffect` 里 `await listen(...)` 返回前组件可能已重挂，dev 下 emit 一次会回调两次。
- Pattern 见 `Layout.tsx`。

---

## macOS Dock 图标切换

- 仅 `window.hide()` 不会隐藏 Dock。
- `hide_main_window` hide 后切 `Accessory`；`show_main_window` show 前切 `Regular`。
- **前端不要直接 `window.hide()/show()`**，一律走 `invoke("hide_to_tray")` / `invoke("show_main_window_cmd")`。

---

## macOS 输入监控授权策略（避免首启系统弹框被遮挡）

- `hotkey::modifier_only::init` 在 spawn `rdev::listen` 前先用 `permissions::input_monitoring_granted()`（`IOHIDCheckAccess`，**静默不弹框**）。
- 未授权则跳过 listen，本会话内 modifier-only 不工作。
- **macOS 修饰键会被外部程序「卡住」**：自动化工具（实测疑似 Codex 的 Skydive）连发「松开全部修饰键」时，flags 不变，rdev 只在 flags 变小时判松开，于是全记成按下；匹配要求集合完全相等，所有纯修饰键快捷键随即失灵。现在每次事件前用 `CGEventSourceKeyState` 剔除卡住的键，且只核对按下超过 500ms 的：系统状态会领先于回调，立即核对会误删快速按放的组合键。已实测该接口能读到 `Fn`（键码 63）。
- Onboarding 通过 `IOHIDRequestAccess` + `relaunch_app` 引导授权。
- **为什么**：避免首启时 listen 自动触发的"Keystroke Receiving"系统弹框被随后 show 的主窗口遮挡。
- 新增"首启即触发系统弹框"的能力（如 enigo / cpal）遵循同模式。

---

## 悬浮录音条（透明、不抢焦点的浮窗）

> 窗口不在 `tauri.conf.json` 里声明：配置 / 尺寸读 `src-tauri/src/overlay/mod.rs`（`ensure_overlay` 与 `WIDTH` / `HEIGHT` 常量）。本节只写读不出的契约。

- **豁免** drag region —— 不应被拖。
- macOS 跨 Space / 全屏可见：`visible_on_all_workspaces(true)`。
- 全屏态下仍不可见时回退"靠声音兜底"，已知平台限制。
- 尺寸由 Rust 统一处理：Windows 固定实际像素，macOS / Linux 使用 logical px；前端**不要自乘 `devicePixelRatio`**。
- 会议悬浮条在主窗口隐藏、最小化或失去原生焦点时显示（`isVisible` / `isMinimized` / `isFocused`）。不能用听写的 `main-focused` 事件判断，它还受路由和弹窗影响。窗口尺寸分三档（Rust `OverlayLayout`：normal / meeting / learning），前端经 `overlay_show` 的 `layout` 指定。托盘隐藏路径清理残留麦克风时需保留会议持有的引用，包括转写连接尚在握手阶段的引用。
- **改窗口尺寸会整窗重绘一帧**：可见内容必须先退场再换尺寸，换完再挂新内容（学习面板先等录音条淡出）。学习档撑大后到隐藏才缩回去，不在新一轮录音开始时缩，否则录音条会闪。
- **悬浮窗收不到 hover**：它永远不是 key window，macOS 的 WebKit 不派发 mouseenter / `:hover`，只有点击有效。需要悬停效果就用 `src/pages/Overlay/cursor.ts` 轮询 `overlay_cursor_position`，不要写 `hover:` 样式后以为生效了。
- **透明区域照样吃点击**：窗口比可见内容大多少，就挡住后面应用多少。学习档由 `useClickThrough` 在鼠标不落在内容上时把整窗设为不接收点击；新增更大的尺寸档时要一起接上，隐藏时必须复位。

---

## 主窗 webview 被系统回收（听写卡死 / 白屏）

- 主窗页面常驻后台、承载听写 worker。macOS WebKit 对**不可见**页面有 inactive 内存上限（实测 4096 MB），超了直接杀 WebContent 进程（`log show --info --predicate 'processID == <openspeech pid> AND category == "MemoryPressure"'` 能看到 `ExceededMemoryLimit`），应用日志里只表现为主窗 JS 日志突然停止。
- Tauri < 2.12（runtime-wry 2.10）不处理 `webViewWebContentProcessDidTerminate`，页面永久白屏；≥ 2.12 默认自动 reload。**不要**给主窗自定义 `on_web_content_process_terminate`，会顶掉这个默认 reload。
- 会话收尾不依赖 reload 是否成功：`lib.rs` 的 `on_page_load`（主窗 Started）→ `dictation::on_main_page_load` 结束当前会话；新 worker 启动时 `dictation_take_orphans` 补失败历史。

## Quick Panel（通用快速操作面板，Spotlight 风格）

> 真相来源：`src-tauri/src/quick_panel/mod.rs`、`src/pages/QuickPanel/`、`capabilities/quick-panel.json`。

通用容器 + 按 `mode` 字符串路由不同视图（首版 `edit-last-record`，后续翻译/问答等同模式挂上来）。Rust 端 `quick_panel::show(app, mode)` 在 emit 之前把 mode 推给前端，前端按 `openspeech://quick-panel-mode` 事件切视图。

### 必须做对的几件 macOS 事

**1. show 不能让 OpenSpeech 成为 frontmost。**
- `Tauri set_focus` 底层调 `[NSApp activateIgnoringOtherApps:]` —— OpenSpeech 一旦 active，**所有 visible window**（包括主窗、即便它被其他 app 挡着）都被 z-order 抬到最前，用户感知就是"按快捷键主窗冒出来"。
- 解法：把 NSWindow 切到 **nonactivating NSPanel**（mask `1 << 7`） —— `[NSApp activate]` 路径短路。
- 但 nonactivating panel 默认 `canBecomeKeyWindow = NO`，textarea 收不到键盘事件。

**2. 动态 NSPanel 子类 + override `canBecomeKeyWindow = YES`。**
- overlay 注释里的"动态子类撞 wry KVO"指的是给 **wry NSWindow class** 创建子类。给 system **NSPanel** 创建子类不撞 —— wry 的 KVO observer 链注册在原 wry class 那侧，跟我们 `object_setClass` 切到的新 panel 子类无关。
- 实现：`objc_allocateClassPair(NSPanel, "OpenSpeechKeyableNonactivatingPanel", 0)` + `class_addMethod(canBecomeKeyWindow → YES)` + `class_addMethod(canBecomeMainWindow → NO)` → `objc_registerClassPair` → `object_setClass`。class 用 `OnceLock` 缓存只注册一次。

**3. hide 时绝对不要用 `[NSApp deactivate]` 或 `[NSApp hide:nil]`。**
踩过的失败方案：
| 尝试 | 失败原因 |
|---|---|
| `[NSApp deactivate]` | **异步**生效，`panel orderOut` **同步**触发 AppKit "find next key window"，主窗（normal NSWindow，canBecomeKey=YES）被 makeKey + raise 到 z-order 最前；deactivate 还没生效主窗已经露脸 |
| `[panel resignKeyWindow]` + `[NSApp deactivate]` | 同上，仍异步 |
| `[NSApp hide:nil]` | 同步够狠，但等价 Cmd+H —— **主窗如果本来 visible 也跟着藏**，下次按快捷键 unhide 时主窗与 panel "一起出现一起消失"，不可接受 |

**正解（Spotlight / Raycast 同款）**：
- `show` 入口最早处用 `[[NSWorkspace sharedWorkspace] frontmostApplication]` 拿 PID，**排除 OpenSpeech 自己的 pid**，存进全局 `AtomicI32`。
- `hide` 时 `[NSRunningApplication runningApplicationWithProcessIdentifier:] activateWithOptions:0` 把前一个 app 拉回前台 —— 那个 app 一旦 active，OpenSpeech 自动让出 frontmost，AppKit 不会再去 OpenSpeech 内部找 next key，主窗 z-order/visible 完全不动。
- 边角：show 时 frontmost == self（用户在主窗里按快捷键）→ 不记录 PID，hide 时 fallback 走 `[NSApp deactivate]`，主窗保持原状。

**4. capability 必加 `core:window:allow-start-dragging`。** drag region 才工作。

### 托盘卡片（mode = `recent-records`）

- 托盘左键 → `quick_panel::toggle_from_tray`，复用同一个 quick panel 窗口，按 mode 在 show 时 `set_size`（两个 mode 尺寸不同，别在 ensure 里写死）。
- 定位用 `TrayIconEvent::Click` 的 `rect`（物理像素、左上原点）：图标在屏幕上半 → 卡片在图标下方（macOS 菜单栏），否则在上方（Windows 底部任务栏）；视觉卡片夹在 work area 内。
- **贴图标那一侧透明边距必须为 0**：四周统一 40px 时，顶部边距压到菜单栏上，macOS 会把整个窗口往下推，卡片被推低正好 40px；Windows 底部边距盖住任务栏会吃掉任务栏点击。Rust 按方向算边距，经 `openspeech://quick-panel-insets` 在 mode 事件前推给前端设 padding。
- **失焦 hide 与托盘点击的竞态**：面板可见时点托盘图标，先到 `Focused(false)` 把面板 hide，Click 随后才到——若不处理会立刻重新弹出。`LAST_BLUR_HIDE_MS` 记录失焦 hide 时刻，400ms 内的托盘点击视为「关」。菜单项触发（anchor=None）不走这个守卫。
- 菜单项「最近识别」没有 rect，用 `Enter` / `Click` 记下的上次图标位置；Linux 不发托盘事件 → 居中。
- 卡片内「打开主窗口」必须**先** `quick_panel_hide` 再 `show_main_window_cmd`：hide 会把前台还给原 app，顺序反了主窗刚激活就被抢走前台。

### 视觉：transparent 圆角窗口的 shadow

- `.shadow(true)`（NSWindow 系统 shadow）+ transparent + 圆角内容 → 底部圆角外露出**矩形 shadow 角**，看起来像两个直角。
- 解法：`.shadow(false)` + CSS `shadow-2xl` 自己画，shadow 跟着 `rounded-2xl` 边界。但 webview 必须**比 panel 视觉尺寸大一圈**（每边 +40px 透明边距），否则 CSS shadow 被 webview 边界裁掉。

> 前端侧契约（drag region 子元素逐个标注、quick panel 多 webview 数据契约）见私仓 `openspeech-frontend` skill。

---

## 会议纪要复制 / 导出（`src-tauri/src/meetings/summary_clipboard.rs`）

- 复制与导出都在本机生成，不经服务器。PNG 和 PDF 共用同一条渲染链路，以保留系统中文字体；Word 保留可编辑正文。
- 原生文件剪贴板只记录文件引用：PDF / DOCX 的缓存文件必须在粘贴期间保留，不能复制完就删。

## Tauri 权限关键项（`capabilities/default.json` 必显式声明）

`core:default` **不含**以下，必须额外加：

| 权限 | 用途 | 漏了会怎样 |
|---|---|---|
| `core:window:allow-start-dragging` | `data-tauri-drag-region` 工作 | 拖拽窗口失效 |
| `clipboard-manager:allow-write-text` | `inject_paste` 写剪贴板 | 文本注入失败（`clipboard-manager:default` 只放 readText） |
| `core:window:allow-hide / -show / -set-focus / -unminimize` | 我们目前通过 Rust 命令包装，capability 留着防误用 | 直接前端调用会被拒 |

**新加 invoke / 插件时显式声明，避免全量通配 `allow-*`。**

---

## 机密存储

- API Key 等机密 **不走 `tauri-plugin-store`**。
- 前端封装在 `src/lib/secrets.ts`，对应后端 `secrets/mod.rs` 的 `secret_set / secret_get / secret_delete`。
- 后端按 `cfg(debug_assertions)` 拆双实现：
  - **release**：`keyring` crate（macOS Keychain / Win Credential Manager / Linux Secret Service），service `com.openspeech.app`。
  - **debug**：写 `~/.openspeech/dev-secrets.json`（`BTreeMap<String,String>` JSON，0600，进程级 `Mutex` 串行），**不进 Keychain**。
  - Why：debug 二进制每次 cargo build cdhash 都变，macOS Keychain ACL 绑 cdhash —— 即便点过"始终允许"，下次重 build 仍当作新进程弹密码框，开发者每天会被打断几十次。dev 数据非生产凭据，落本地文件足够；prod 行为不变。
  - 同款 dev/release 拆法见 `openloaf/storage.rs`（OpenLoaf SaaS token 存储）。
- `#[tauri::command]` 三件套签名不变，前端与 `ai_refine/mod.rs` 等调用方不感知。

### 听写自定义供应商（Dictation custom providers）的两半存储

一份 provider 配置在磁盘上**横跨两个文件**，dev / release 路径不同但结构一致。新增字段或排查"凭证读不到"时记得两边都看。

| 部分 | 字段 | dev 路径 | release 路径 |
|---|---|---|---|
| 非机密 | `dictation.customProviders[]` 的 `id / name / vendor / tencentAppId / tencentRegion`、`dictation.activeCustomProviderId` | `~/Library/Application Support/com.openspeech.app/settings.json`（tauri-plugin-store，dev/release 同路径，identifier 都是 `com.openspeech.app`，无 `.dev` 后缀） | 同 dev |
| 机密 | aliyun `apiKey` / 腾讯 `secretId + secretKey`，**整段 camelCase JSON** 存在 keyring entry 名 `dictation_provider_<provider-id>` 下 | `~/.openspeech/dev-secrets.json` 里的同名 key（值是 JSON 字符串，再被外层 BTreeMap 包一层） | macOS Keychain / Win Credential Manager / Linux Secret Service |

代码：前端 `src/lib/secrets.ts`（`saveDictationProviderCredentials` / `loadDictationProviderCredentials`），后端 `src-tauri/src/secrets/mod.rs`（`load_dictation_provider_credentials_for_rust`）；DTO 透传见 `src/lib/dictation-provider-ref.ts` + `src-tauri/src/asr/byok.rs` —— **AppID / region 走 IPC 透传，secretId / secretKey 永远不通过 IPC**。

**dev 调试 tips：**
- 想直接看 / 改本机 dev 凭证：`cat ~/.openspeech/dev-secrets.json`，找 `dictation_provider_<id>`，value 是字符串化的 `{"vendor":"tencent","secretId":"...","secretKey":"..."}` 或 `{"vendor":"aliyun","apiKey":"..."}`。
- 想看公开字段：读 `settings.json` 的 `dictation.customProviders[]`，按 `id` 跟 dev-secrets.json 对得上。
- 重 build / 清数据后丢失测试 provider：dev-secrets.json 不会因为重 cargo build 失效（与 release 的 Keychain cdhash 行为不同），所以正常情况只会丢公开字段（settings.json 是 `~/Library/Application Support/...` 不会被 cargo clean 清）。如果两边都丢了，要么手填 UI 一遍，要么自己写一个 dev-only seed 脚本（仓库里目前**没有**统一的 dev fixture loader，加之前先在 PR 描述里说清意图）。
- ❌ 别把 secretId/secretKey/apiKey 写进 settings.json 或 localStorage —— `src/lib/secrets.ts:4` 的注释里有"不要"二字。

---

## 托盘「停止录音」兜底 + Fn 被 macOS 吞键

- **根因**：听写是 toggle 模式，停止只有「再按一次绑定键」一条路。绑定键若是 Fn 且 macOS `AppleFnUsageType≠0`（系统设置「按下🌐键时」= 切输入法 / Emoji / 听写），按 Fn 被系统层整键消费、rdev 收不到 → 录音永久卡住、overlay 常驻、updater 一直 `deferred: recording`。没有录音时长自动 abort。
- **退路**：录音中托盘出现「停止录音」项。显隐由 `dictation` runtime 在状态变化时调 `tray::tray_set_recording` 推送；菜单事件 `tray::stop_recording` → `dictation::on_tray_stop()` 直接结束录音（不唤出主窗、不依赖热键）。这是唯一不依赖被吞热键的出口，不能删。
- **根因可见化**：`commands::fn_usage_type` 读 `defaults read com.apple.HIToolbox AppleFnUsageType`（缺省 0，非 macOS 恒 0）；`HotkeyBinder.tsx` 在绑定含 Fn + macOS + 值≠0 时挂软警告 `hotkey:warning.fn_usage_conflict`。**app 在用户态拦不住系统层吞键，只能可见化 + 给退路。**

## Autostart

- `syncAutostart(desired)` 只在期望 ≠ OS 实际时写注册项。
- boot 与设置 Switch 改动各同步一次。
- 失败只记日志，不阻断。
