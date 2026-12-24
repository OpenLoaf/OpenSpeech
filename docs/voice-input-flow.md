# 语音输入核心流程

## 触发方式

两种模式并存，用户在设置中切换：

| 模式 | 行为 | 适用场景 |
|---|---|---|
| **Push-to-Talk（默认）** | 按下开始录音，松开结束并触发转写 | 短句、指令 |
| **Toggle（切换）** | 单击快捷键开始录音，再次单击或 `Esc` 结束 | 长段口述、免手模式 |

> Push-to-Talk 为默认；Toggle 需由另一个独立快捷键激活，默认未绑定（见 [hotkeys.md](./hotkeys.md)）。TypeLess 的做法是 Fn + Space，OpenSpeech **MVP 不支持 Fn 作为修饰键**，默认组合全部走 `Ctrl + Shift + ...`。

## 状态机

**听写会话状态只有一份，归 Rust 所有**（`src-tauri/src/dictation/`）。主窗页面、悬浮条都只渲染它的快照、只发意图，不自己推导状态。

```
                 ┌─ 未登录 ─▶ Blocked 事件（弹登录 / 悬浮条提示），不开麦克风
  Idle ──按键──┤
                 └─ 通过 ─▶ Recording ──再按 / ✓──▶ Transcribing ─▶ Refining ─▶ Outputting ─▶ Idle
                              │   │                   │            └▶ Translating ─┘
                              │   └─ < 1.3s ─▶ Idle（误触丢弃）
                              ├─ Esc / × ─▶ Idle（音频存历史，不转写）
                              ├─ 麦克风中断 / 登录失效 / 余额不足 ─▶ Failed
                              └─ 整段无人声 ─▶ Failed(silent)
  Refining ──再按同一快捷键──▶ Outputting（跳过 AI 优化，输出原始转写）
  处理中（Transcribing/Refining/Translating）× ─▶ Idle（保留原文进历史）；Esc ─▶ Idle（丢弃）
  Failed ──2.5s / Esc / 下次按键──▶ Idle
  Recording / 处理中 ──主窗 worker 失联──▶ Failed(worker_lost)（音频保留，补一条失败历史可重试）
```

主窗页面是听写 worker 的宿主。它重新加载（WebContent 进程超内存被系统回收后自动 reload）时，旧 worker 连同手上的会话一起消失，Rust 检测到主窗重载即结束当前会话；Refining 阶段请求跳过 AI 优化后 3 秒仍未开始输出，也按 worker 失联处理，不让悬浮条无限计时。

| 模块 | 职责 |
|---|---|
| `dictation::machine` | 纯状态机：`Input` → 新状态 + `Effect`，无 I/O，全部转移有单测 |
| `dictation::mod` | runtime：执行 effect（开关采集、提示音、托盘、ESC 吞键、悬浮条弹出），广播快照，暴露 `dictation_*` 命令 |
| `dictation::output` | 按会话隔离的注入队列：带游标，流式文本整段传入、按游标算差量；收尾按游标补齐剩余部分 |
| 前端 `stores/recording/worker.ts` | 接 Rust 会话事件，启动实时 ASR、跑管线、写历史、弹提示 |
| 前端 `stores/recording/pipeline.ts` | 转写 → 整理 / 翻译 → 输出 → 历史；每步带 session_id，会话结束（AbortController）立即停手 |
| 前端 `stores/recording/store.ts` | 快照投影：refining→transcribing、outputting→injecting、failed→error，供页面订阅 |

事件（`openspeech://dictation/*`，广播所有 webview）：`state`（快照，带 seq）、`started`、`process`、`ended`、`blocked`、`skip-refine`、`mode-switched`。前端上报：`dictation_report_stage` / `dictation_output` / `dictation_finish` / `dictation_complete` / `dictation_fail`，**Rust 丢弃过期 session_id 的一切上报**。

关键不变量：

1. **开录鉴权在 Rust 做**：`自定义听写供应商已配齐 || 已有 SaaS 会话`，否则静默恢复登录（≤1.5s），仍失败则发 `blocked`，**绝不打开麦克风**。录音中登录失效 → 立刻停录、保存音频、标失败，登录回来自动重转。
2. **会话配置开录瞬间冻结**（分段模式 / AI 整理 / 逐字注入 / 剪贴板），中途改设置不影响本轮。
   整理连不上 OpenLoaf 服务（系统离线，或请求在发出阶段就失败：断网 / DNS / 握手）时，识别原文已在手，直接输出原文、不弹故障提示，历史照常记为成功并留一句说明。系统离线时根本不发请求，也不进「整理中」。HTTP 5xx / 积分 / 登录失效 / 流中断仍按原样提示；自定义整理供应商不适用（可能是本机模型，连不上多半是配置错）；翻译失败照旧提示。
3. **输出只有一个出口**：Rust 输出队列。流式 delta 按 `taskId === session_id` 严格配对；AI 整理取消（跳过 / 取消）由 Rust `ai_refine::cancel_task` 中止 SSE 流。
4. **Failed 自动回收**：2.5s 后回 Idle，Esc 或下一次按键立即回收。

### 悬浮条显隐策略（与主窗口焦点联动）

悬浮录音条的 **逻辑可见性**（"是否在录音流程中"）与 **物理可见性**（OS 窗口实际是否 show）拆成两层：

- **主窗口处于前台焦点时**，即使状态处于 Recording / Transcribing / Injecting / Error，OS 悬浮条**不显示**——Home 页的 Live 面板已经提供等价信息（状态标签、波形、实时文字、取消/确定按钮），屏幕底部再叠一个浮窗属于视觉重复。
- **主窗口失焦后（用户切到别的应用、或最小化主窗）立即显示** OS 悬浮条；用户切回主窗口（主窗口重新获得焦点）则悬浮条物理隐藏，逻辑状态保持不变（继续录音/转写）。

实现：Rust `overlay::DESIRED_VISIBLE` 跟踪逻辑可见性（`show()` 置 true、`hide()` 置 false），主窗口 `WindowEvent::Focused` 事件由 `overlay::on_main_focus_changed` 在 desired=true 时按焦点切换物理显隐。前端无须感知此策略。

### Home Live 面板：录音结束后保留结果

Home 页 Live 面板与 OS 悬浮条**不共享淡出策略**：状态机回 Idle 时悬浮条直接消失，但 Home 面板**必须保留最近一次结果**，挂到屏幕上等用户主动处置。

- 触发条件：FSM 经历 `recording/transcribing/injecting/translating → idle` 且本次拿到了非空 transcript（partial 或 final 任一）。
- 关闭路径：
  1. 用户点结果面板右上角 `✕`
  2. 用户再次按下听写快捷键开启新一轮录音（新一轮的 live 内容会替换掉上一次的 result）
  3. **10 秒自动淡出**——给用户够时间核对刚说的话，但不让结果永久占位
- 不会因焦点切换或点击其他位置消失。
- 视觉差异：Live 阶段使用 accent 色边框 + tag (READY/LISTENING/TRANSCRIBING/INJECTING)；Result 阶段恢复默认灰边框 + tag `// RESULT` + 副文案"已写入输入框 · 按快捷键开始下一次"。

理由：录音结束 → injecting 200ms → idle 太快，用户根本看不清自己刚说了什么；保留结果让用户可以核对、复制（未来扩展），与"按快捷键继续下一句"的连续工作流一致。OS 悬浮条不做同样保留，因为它在主窗失焦时才显示，逻辑场景就是"立刻消失让位给目标应用"。

## 详细业务规则

### 触发
1. 快捷键在**任何前台应用**均可生效，包括全屏、游戏、虚拟机窗口。
2. 当 OpenSpeech 主窗口处于焦点时，快捷键依然生效。
3. 当麦克风权限未授予时，触发快捷键必须引导用户前往系统权限设置，不得静默失败。
4. **必须存在可写入的光标焦点**才会开始录音；若系统焦点在不可编辑的区域（桌面、菜单栏、只读窗口），触发时给出轻提示"当前位置无输入框"，不进入 Recording。
5. **后端可用性 Gate（Rust `dictation::on_hotkey`）**：已登录 SaaS，或自定义听写供应商已选中且存在（前端经 `dictation_set_config` 推 `customDictationReady`），否则先静默恢复登录；仍不通过则不进入 Recording、不开麦克风，发 `openspeech://dictation/blocked`。前端按主窗是否激活分两条路径：
   - **主窗激活**（`isFocused() || (isVisible() && !isMinimized())`）⇒ `useUIStore.openLogin()` 直接弹 LoginDialog。
   - **主窗已隐藏到 tray 或最小化** ⇒ 悬浮条 toast + "去登录"动作按钮，不强行拉前台。

快捷键按下后 Rust 在同一帧推进状态机并广播快照，悬浮条直接渲染 Recording（没有「启动麦克风中」的乐观预览）；采集在后台线程打开，打不开时 Rust 发结构化 `mic-start-failed`（权限、设备缺失、占用等具体原因）并回到 Idle。

转写与 AI 整理期间，悬浮条每秒更新已等待时长，不展示虚假的百分比；收到流式文字后显示已整理字数。模型尚未返回首段文字时，内容本身无法提前更新；在 Refining（第二段 AI 优化）期间再次按本轮快捷键，或点击“跳过 AI 优化”，立即中止优化请求并输出第一段的原始转写，不开启新录音。取消不依赖响应头或下一帧流式文字到达，历史按成功记录原文。

### 录音
1. 采样率 / 声道数**跟随系统默认输入设备**（多数 Mac/Win 会是 44.1 kHz 或 48 kHz 立体声）；**不做重采样**，采集到的 f32 原样进 WAV（16-bit PCM 编码）。送到 SaaS realtime ASR 的帧在 cpal 回调里临时做 mono downmix + PCM16 量化，不影响落盘文件。
2. **录音时长无客户端硬上限**——用户一直按着就一直录。唯一的终止条件是服务端 realtime 会话的 2 小时上限（`closed{reason:"max_duration"}`），正常听写远低于此。内存与磁盘占用：`Zeroizing<Vec<f32>>` 按帧追加，2 小时 48kHz 立体声约 1.4 GB RAM + 落盘 WAV 约 700 MB——MVP 不做 early-dump，接近 2h 时用户几乎都主动松手了。
3. 录音过程中按 `Esc` 立即取消：同时 `audio_recording_cancel`（丢 PCM buffer）+ `stt_cancel`（关 realtime WebSocket，丢弃已到达的 Partial / Final）；**本次不写 history**。
4. 录音采集阶段在内存缓冲（`Zeroizing<Vec<f32>>`），**松开快捷键时并行**：Rust 落盘 `recordings/<yyyy-MM-dd>/<id>.ogg`（按本地日期分子目录） + realtime session 发 `send_finish` 等 Final。路径与 DB schema 见 [privacy.md](./privacy.md#录音文件落盘路径) 与 [history.md](./history.md#录音文件)。
5. **内存音频必须 zeroize**：`Zeroizing<Vec<u8>>` 容器承载采集期的 PCM；落盘到 WAV 文件后，内存副本立即 drop（zeroize 自动触发）。panic/崩溃 handler 同样显式清零，避免 crash dump / swap 泄露。
6. **松开事件丢失兜底**：PTT 模式下若用户按下后立即 Cmd+Tab 切走应用，`tauri-plugin-global-shortcut` 的 Released 事件可能丢失。应用在进入 Recording 时，全局键事件监听线程（`rdev`）同时订阅所有已注册快捷键的修饰键 keystate；每 200 ms 查询一次当前物理键状态，若检测到原组合已全部释放则主动触发"松开"逻辑。无客户端时长硬上限，松开事件兜底只靠 keystate 轮询 + 服务端 2h max-duration。
7. **录音设备变更**：录音中若系统默认输入设备切换（拔耳机 / 切蓝牙），cpal 会发出 device change 事件；静默 rebind 到新默认设备，悬浮条闪一下 `DEVICE SWITCHED` 提示，录音不中断；若 rebind 失败则进入 Error。
8. **麦克风不可用 / 被其他应用抢占**：共享使用不拦截；启动失败时按已知原因提示占用、权限或设备断开，并引导停止其他应用录音或切换麦克风。初始化超时不能直接判定为独占。录音中 cpal stream error → 立即进入 Error，提示麦克风连接中断及已知原因；未知原因不推断为占用。约 3 秒未检测到人声时仅提醒检查静音、输入音量及所选设备，录音继续。
9. **连续触发**：Refining 阶段再次按同一快捷键跳过 AI 优化并输出原始转写；不同快捷键，以及转写 / 翻译 / 输出阶段的按键仍忽略。鉴权检查进行中的按键丢弃；100ms 内的重复按下视为系统重复事件。录音时长按 Rust 原生快捷键事件时间计算。

### 录音中切换模式（听写 ↔ 翻译）

录音过程中可以**互切听写与翻译模式**，仅在 **UTTERANCE（整句模式）** 下生效。

1. **触发方式**：录音中（`state ∈ {preparing, recording}`）按"另一种"激活键。
   - 听写录音中按翻译快捷键 → 切到翻译模式
   - 翻译录音中按听写快捷键 → 切到听写模式
   - 反复按可来回切换；切换不结束本次录音
2. **副作用**：仅切 `activeId`，不停 cpal、不动 PCM 缓冲、不影响录音时长。`lastPressAt` 同时被重置——避免下一次"同 id toggle off"被错误判定为 too-short discard。
3. **REALTIME 模式不支持切换**：边录边出字已经把听写阶段的 partial 流式注入到光标，半道切翻译会让"已注入听写文本 + 后续翻译输出"拼接成乱码。该路径下"另一种激活键"按下被忽略（仍回 hotkey listener 默认分支处理）。
4. **finalize 时决定路径**：UTTERANCE 模式录音过程纯采集 PCM，松手后才根据 **当前 `activeId`** 决定走 `translate=true` 走翻译 chat stream 还是普通听写注入（`finalizeAndWriteHistory` 686 行 `translateMode = activeId === "translate"`）。所以"切换"在录音流程内永远 cheap，最终走哪条只看松手那一瞬的 activeId。
5. **悬浮条 UI 反馈**：
   - **pill 中心**保持 wave 连续——录音波形不被切换提示打断，避免"断一拍"的体感。
   - **TranslateIndicator**（pill 上方独立 motion 元素）承载所有切换过渡 + 稳态显示：
     - **切到翻译**：indicator 出现 → 内层文字 crossfade 显示"切换为翻译模式"~1.8s → 切回稳态"翻译模式 · <目标语言>"持续到录音结束
     - **切到听写**：indicator（如果是从翻译切来则已存在）→ 内层文字 crossfade 显示"切换为听写模式"~1.8s → 因 `translate.active=false` 自动退场
     - 显示条件：`state.translate.active || state.modeSwitchHint !== null`，过渡 hint 让 indicator 在 active=false 路径下仍有"壳子"挂提示文字
6. **事件契约**：
   - 主窗 `recording.ts` 切换分支：先 emit `openspeech://translate-active { active, lang }` 同步 active 稳态，再 emit `openspeech://mode-switch-hint { kind: "translate" | "dictation" }` 触发过渡文字
   - overlay 端 `useOverlayMachine.showModeSwitchHint(kind)` 启 1.8s timer 自动 clear `modeSwitchHint`；切换期间连按会 reset timer + 替换 kind
   - 首次进入翻译模式（按 translate 快捷键直接开始录音）只 emit `translate-active`，不 emit `mode-switch-hint`，indicator 直接显示稳态"翻译模式 · <目标语言>"

### 转写（通过 OpenLoaf SaaS realtime ASR）
1. **走 `openloaf-saas` Rust SDK 的 `client.realtime().connect("realtimeASR")` WebSocket 通道**，不是传统 REST 批量上传。cpal 回调边录边把 PCM16 帧喂给 session，服务端边识别边下发 Partial/Final/Credits 事件。实现见 `src-tauri/src/stt/mod.rs`；SDK 用法见 skill `.claude/skills/openloaf-saas-sdk-rust/`。
2. 按下快捷键 → `startRecordingToFile(id)` 成功后立刻 `startSttSession()` 建连并发 start 帧（`lang=zh / sampleRate=<设备原生> / channels=<设备原生> / encoding=pcm16`），cpal 回调自此把每帧都转发到 realtime worker。
3. 松开快捷键 → `stopRecordingAndSave` 与 `finalizeSttSession` **并行** `allSettled`：前者落 WAV，后者发 `send_finish` 等最多 `FINALIZE_WAIT_MS = 3s` 拿 Final。Final 非空 → history.status=success；空串 / 超时 / session 异常 → history.status=failed（text 占位 `（未能获取转写结果）`）。
4. **未登录直接拒**：`stt_start` 会先检查 `OpenLoafState::authenticated_client()`；未登录则不建 WS 连接，仅本地录音 + 落 history 占位文字。**正常路径下不会到这里**——前端 Gate（见上文"触发 §5"）已经把"既未登录又没配 BYO"的情况拦在 Idle，Rust 这层只做兜底（例如 token 过期还没刷成功就触发录音的瞬态）。
5. **余额不足**：服务端下发 `closed{reason:"insufficient_credits"}`；前端 `openspeech://asr-closed` 监听到后立即切 Error 态，文案"余额不足，已取消本次转写"。
6. **idle 60s / 2h max-duration** 服务端会主动关 session——hold-to-speak 持续发帧天然续活；用户真按满 2 小时时触发 `closed{reason:"max_duration"}`，视为会话结束，history 按 failed 落（Final 没拿到）。
7. **语种**：MVP 固定 `lang=zh`；未来在 Settings "听写 → 语言" 里提供下拉覆盖 start 帧 `lang` 字段。
8. **Transcribing 态 Esc 的精确语义**：UI 立即调 `stt_cancel` 关会话，丢弃任何已到达的 Partial / Final；history 不落盘（等同"用户没完成一次完整说话"）。
9. **整句听写 + OpenLoaf 云端（默认）**：录音期间边说边传（`OL-TL-RT-007`），麦克风一停就由 Rust 发 Finish，松手后只等尾句。它只负责提速：连不上 / 断线 / 2.5s 内没正常收尾都不提示、不中止录音，自动改用录音文件转写；上面第 4、5 条的提示由那次文件转写给出。悬浮条会显示实时文字，回退时清空并显示「识别中」。开场只识别出一个字或全是语气词时先不显示（多半是麦克风录到的开始提示音），等后面的字或定稿来了再出。

### 注入
1. **注入落点 = 松手瞬间的前台焦点**（不再是按下快捷键时的快照），支持"在 A 起录、切到 B 的输入框落字"的常见用法。两层策略：
   - 流式逐字注入被 gate 在**录音起点**那个 app（中途切走的 app 不会飞进字，典型：录 A 中途切 B 看消息）；
   - 松手后整段 paste 兜底打到**当下**前台焦点，落点能否写入由注入前 AX 现场判定兜底（不可写则降级剪贴板 + Toast）；
   - **历史 `target_app` / `focus_title` 与 AI refine 排版按真实落点（松手瞬间前台 app）记录**，不是录音起点——用户在 A 起录、切到 B 落字时，历史与 AI 排版都反映 B。注入机器内部（流式 gate / axUnreliable / tail 路由）仍用起点快照，二者职责不同。
2. 默认注入方式：**写入剪贴板 + 模拟粘贴快捷键**，粘贴后恢复原剪贴板内容。
3. 备选注入方式：**逐字符模拟键盘输入**（在设置中切换）。
4. 若注入时目标应用已最小化 / 已退出 / 焦点已变为不可写区域：降级为"写入剪贴板 + 非侵入 Toast 提示'文字已复制，按 Cmd/Ctrl+V 粘贴'"。
5. **Windows UIPI 阻断**：用户以普通权限运行 OpenSpeech，但目标应用是"以管理员身份运行"（cmd、部分编辑器）时，`enigo` 模拟键盘会被 UIPI 静默阻止。检测到此情形时降级剪贴板 + Toast 明示"目标应用权限高于 OpenSpeech，请以管理员启动 OpenSpeech 或手动粘贴"，并提供"一键重启为管理员"按钮。
6. **Linux Wayland**：剪贴板注入依赖 `wl-copy`，粘贴模拟依赖 Portal；若 Portal 不可用，降级为仅剪贴板 + Toast "请手动按 Ctrl+V 粘贴"。
7. **macOS Accessibility 运行时撤销**：每次注入前调用 `AXIsProcessTrusted()` 预检；失败则走剪贴板兜底 + Toast 并引导回授权。

### 历史记录
1. 每次成功转写必须记录一条。
2. 失败的转写也记录，但标记为失败状态，可"重试"。
3. **用户 Esc 取消的录音，若已完成转写也进入历史**（状态标记为 cancelled）——用户仍可从历史中复制或重新注入。
4. **录音 / 转写已经发生后，任何远端错误都不应吞掉 history 与本地录音文件。** 即使 SaaS 401（access_token 真过期）需要弹登录框，也仅弹框，不得 `discardRecording` / 切 idle / 回收 PCM。raw transcript 已拿到就按 `status=success`、`refined_text=null` 落 history；transcript 没拿到就按 `status=failed` 落 history（占位文字 + 错误码）。"录音是本地资产"——任何远端故障都不该把它销毁。
5. **BYOK 自定义 AI provider 的 401 / auth 错误绝不能走 OpenLoaf 登录路径。** 用户填错自家 provider 的 key 时，应按"AI provider 失败"toast + "切到 SaaS"action 处理，不能弹 OpenLoaf 登录框（OpenLoaf 登录态本身根本没问题）。前端按 `aiSettings.mode === "custom"` 优先级判断，不要靠错误串子串 grep。
6. 记录内容见 [history.md](./history.md)。

## 边界情况

| 情况 | 规则 |
|---|---|
| 录音时长 < 1.3 s | 视为误触，直接回到 Idle，不转写、不留文件、不写历史 |
| 录音期间麦克风断开 | 立即丢弃采集，进入 Failed(mic_interrupted)，写一条失败历史 |
| 录音期间网络断开 | 录音完成后在 Transcribing 阶段失败 |
| 焦点应用消失（被关闭） | 注入降级为写入剪贴板并提示 |
| 用户在 Transcribing 阶段再次按下快捷键 | 忽略，当前任务继续（不开启并发录音） |
| 用户在 Recording 中再次按下另一个听写快捷键（PTT 与 Toggle 并发） | 状态机 Recording 中忽略所有听写类快捷键按下事件（内部日志计数，不提示） |
| 系统锁屏 / 休眠 / 切账户 | 订阅 session 事件；非 Active session 时暂停监听全局快捷键；恢复后自动重新注册 |
| 系统内存不足导致 cpal 回调卡住 | 录音线程独立心跳，>2 秒无样本回调强制 abort，进入 Error |
| 外接显示器拔出 / 悬浮条坐标越界 | 监听 monitor change，越界自动 reparent 回主显示器底部中央 |
