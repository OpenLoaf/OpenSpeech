# 历史记录规则

## 存储位置

本地 SQLite：`openspeech.db` 的 `history` 表，落在 Tauri `app_data_dir` 下（各平台路径见 `docs/privacy.md`）。

## 每条记录包含

| 字段 | 说明 |
|---|---|
| id | 唯一 ID，格式 `YYYYMMDDHHMMSSmmm-xxxx`（17 位本地时间到毫秒 + 4 位 base36 随机）。字典序 == 时间序，便于按日期检索。生成逻辑见 `src/lib/ids.ts`。 |
| type | 类型：`dictation`（听写） / `ask`（问 AI） / `translate`（翻译） |
| text | 转写/生成的最终文字 |
| status | `success` / `failed` / `cancelled` |
| error | 失败 / 异常原因（人话，已 i18n）。`failed` 时**必有**值；`success` 时也可能有值——AI 整理 / 翻译 phase2 等"主流程已成功但有副作用错误"会写一条备注，UI 用黄色 NOTE 标出。`cancelled` 始终为 NULL。 |
| duration_ms | 录音时长 |
| created_at | Unix 时间戳（毫秒） |
| target_app | 文字**实际落点**应用的可识别名称（如 "VSCode"、"Chrome"）。成功注入路径取**松手瞬间**的前台 app（用户在 A 起录、切到 B 落字时记 B）；cancelled / 失败 / debug 等无注入路径回退到录音起点 app；若无法获取则为空 |
| audio_path | 录音文件的**相对路径**（相对 `app_data_dir`），新版形如 `recordings/<yyyy-MM-dd>/<id>.ogg`，迁移前老记录可能仍是 `recordings/<id>.{ogg,wav}`。未保存音频的记录（如 `cancelled`、或"关闭音频保存"设置开启时）该字段为 NULL |
| asr_source | 实际走的 ASR 通道：`saas-realtime`（实时转换，或整句听写采用了边说边传的结果）/ `saas-rest`（文件转写）/ `byo` / `local`。schema v3 之前的老记录为 NULL |
| ai_model | AI 优化使用的模型预格式化展示串（如 "OpenLoaf SaaS" / "{provider name} · {model}"）。未启用 / 未尝试 = NULL |
| refined_text | AI 优化后的书面化文本；仅 UTTERANCE + `aiRefine.enabled` 时产生。**判断"是否做过 AI 优化"必须看 `segment_mode` + `aiRefine.enabled` 配合**，不能仅凭 `refined_text != null` 反推（refine 失败时也会是 null，会误判） |
| segment_mode | 该次记录使用的分段模式：`REALTIME` / `UTTERANCE`。schema v4 之前的老记录为 NULL |
| provider_kind | 实际承载本次转写的供应商通道。命名规则 `<vendor>-<channel>`：`saas-realtime` / `saas-file` / `tencent-realtime` / `tencent-file` / `aliyun-realtime` / `aliyun-file`。schema v4 之前的老记录为 NULL |
| debug_payload | DEV 构建或 beta 通道下捕获的 LLM 请求快照（URL / model / body 的 pretty JSON 字符串；refine + 翻译 phase2 累积成 JSON 数组）。门槛是 `isDebugCaptureEnabled()`（`src/lib/debugCapture.ts`：DEV 或更新通道 = beta）；stable 通道的正式版恒为 NULL，只存本地不上传。复制 Debug 信息按钮直接读这一列，不再实时拼接。schema v10 之前的老记录为 NULL |
| text_edited | 用户在历史详情里手动改写后的最终文本；NULL = 没改过。**与 `text` / `refined_text` 并存不互覆盖**：原始 ASR 与原 refine 结果作为 diff 基线保留下来，便于后续异步词典分析任务比对。schema v11 之前的老记录为 NULL |
| text_edited_at | 上次手动编辑时间戳（ms）。后续异步 AI 词典分析任务挑"近期编辑"喂模型时按这列排序。NULL = 未编辑过 |
| focus_title | **落点**前台窗口标题（如 "main.rs — vscode"），与 `target_app` 同源（成功路径取松手瞬间，无注入路径回退录音起点）；拼到 ConversationHistory 段每条历史里给模型做窗口/任务级偏置。schema v12 之前的老记录、retry、拿不到 title 时为 NULL |
| project | 录音时前台 app 里打开的**项目目录**（绝对路径）。目前只有 Orca 能查到（其自带 CLI 的本机 RPC `worktree.ps`，见 `src-tauri/src/active_app/orca.rs`），查不到 / 其它 app = NULL。有值时 ASR 与 AI 优化上下文里的历史**按项目取**（跨 app 也算同项目），不再按 `target_app` 取——Orca 一个窗口装着多个项目、标题恒为 "Orca"。完整路径只存本机，发给模型的只有最后一段目录名。schema v21 起 |
| learning_lang / learning_text | 语言学习的译文及其语言代码（`en` / `ja` …），两列同时有值或同时为 NULL。译文在文字输出之后才翻译完，由前端回写；规则见 [language-learning.md](./language-learning.md)。schema v23 起 |
| speaker_auto_json | 会议专用：`speaker_names_json` 里按声音自动认出、用户还没确认的说话人编号（JSON 数组）；规则见 [voiceprint.md](./voiceprint.md)。schema v25 起 |

**不保存**：模型请求/响应的完整内容（仅保留最终 `text`）。

## Schema migrations

| Version | 改动 | 触发实现 |
|---|---|---|
| v1 | 初始 schema | `src-tauri/src/db/mod.rs` |
| v2 | 加 `target_app` | 同上 |
| v3 | 加 `audio_path` / `asr_source` / `ai_model` | 同上 |
| v4 | 加 `segment_mode` / `provider_kind` | `migrate_to_v4`（追加 PR-8） |
| v10 | 加 `debug_payload` | `src-tauri/src/db/mod.rs` |
| v11 | 加 `text_edited` / `text_edited_at` | 同上 |
| v12 | 加 `focus_title` | 同上 |
| v21 | 加 `project` | 同上 |
| v23 | 加 `learning_lang` / `learning_text` | 同上 |
| v25 | 加 `speaker_auto_json`；新建 `voice_people` / `voice_samples` 表 | 同上 |

老记录这两列回填策略：保持 NULL，UI 详情页按 i18n key `history.detail.{segment_mode,provider_kind}.<value>` 翻译，命中 NULL 时显示 "—"。

## 录音文件

- 每条 `success` / `failed` 记录对应一个 OGG 文件（迁移前老记录可能是 WAV），路径由 `audio_path` 指向；新版实际文件落在 `app_data_dir/recordings/<yyyy-MM-dd>/` 下，按本地日期分子目录方便用户翻历史。
- 文件名即 `id`（新版带 `.ogg` 后缀，老库可能 `.wav`），因此文件系统和数据库始终通过同一 ID 对齐。
- `cancelled` 记录按规则"请求未发出 ⇒ 不生成记录；请求已发出 ⇒ 生成记录但保留 text 不注入"；音频是否落盘取决于录音是否持续到 stop 点（当前实现：cancelled 不落盘，保留灵活度）。
- 删除一条记录 / 清空历史 / retention 到期清理时，对应的 WAV 文件必须同步删除（由后端清理 orchestrator 负责，见 task #13）。

## 保留策略

用户在"历史记录"页顶部选择保留时长：

| 选项 | 含义 |
|---|---|
| 永远 | 默认值；永不删除 |
| 90 天 | 超过 90 天的记录每次启动时自动清理 |
| 30 天 | 同上 |
| 7 天 | 同上 |
| 不保存 | 不写入数据库；仅当前会话可见（重启后清空） |

修改保留策略时：
- 缩短时长：下次启动生效（不即时删除过往记录）
- 改为"不保存"：立即清空历史记录，弹窗二次确认

## 列表展示

1. 按日期分组：今天 / 昨天 / 本周 / 更早。
2. 每条显示时间、文字预览（首行，超出截断）。
3. 支持筛选：全部 / 收藏 / 听写 / 问 AI / 翻译。收藏在全应用统一用心形图标；「收藏」标签里有学习译文的记录默认显示译文，便于复习。
4. 支持文本搜索：模糊匹配原始文本、AI 优化后的文字、用户改过的文字、语言学习的译文、目标应用与项目名、失败原因。
5. 有多种文字的记录可在「AI 优化 / 原始文本 / 学习语言名」之间切换，没有的那种不出现；复制的是当前显示的那一种。看译文时可以朗读。

## 操作

每条记录支持：
- **播放原始录音**（仅当 `audio_path` 非空）：直接在列表内播放本机 WAV 文件；同一时刻最多只有一条录音在播，切到别的行会自动暂停当前。右侧的状态图标（✓）在有录音时替换为 Play/Pause 按钮。
- **复制**：复制 text 到剪贴板。
- **修改**（仅 success / cancelled-with-text）：弹编辑 Dialog，把识别错的地方改对；详见下方"编辑规则"。
- **重新注入**：把 text 写入当前焦点输入框。
- **重试**（仅 failed 记录）：重新发送原始请求到大模型。
- **删除**：单条删除，无需二次确认。

## 编辑规则

用户可以在历史列表 / 详情里手动改一条记录的最终文本：

1. 编辑入口：行上下文菜单的「修改」、详情 Dialog footer 的「修改」按钮。失败记录不允许编辑（无可改的内容）。
2. 编辑基线 = `refined_text ?? text`——用户在详情里看到的"AI 给的最终版"。Dialog 上方 readonly 显示基线，下方 textarea 给用户改。
3. 保存时写 `text_edited` + `text_edited_at`。如果用户改完后内容与基线完全一致，按"撤销编辑"处理（落 NULL），避免脏列。
4. 「撤销修改」按钮：直接清空 `text_edited`（落 NULL），列表恢复显示基线。
5. 列表 / 详情默认显示优先级：`text_edited > refined_text > text`。`text_edited` 存在时加一枚黄色「已修改」chip。「原始文本」切换按钮始终显示原 ASR `text`。
6. 写入后 emit `openspeech://history-text-edited` 事件，payload `{ id, original, edited, at }`：后续**异步 AI 词典分析任务**订阅此事件消费 diff，由 LLM 决定是否把修改写入词典。本期只落数据 + 广播事件，订阅方不在范围。
7. retention=`off` 时不写 DB，仅更新内存（与 add 一致）；下次启动后编辑信息一并消失。

## Cancelled 状态规则

- 用户 `Esc` 中途取消录音时：
  - 若大模型请求尚未发出：不生成历史条目。
  - 若大模型请求已发出并返回结果：生成一条 `cancelled` 记录，保留 text，但**不执行注入**。
- 此规则保证用户"误按取消"时，文字不会丢失，可从历史恢复。

## 隐私约束

- 历史记录仅存储在本地数据库，不上传任何服务器。
- 卸载应用时提示用户选择是否同时删除历史记录。
