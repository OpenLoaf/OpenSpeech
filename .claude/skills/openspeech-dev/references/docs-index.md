# 业务规则索引（docs/）

> 何时读：实现或改动任何面向用户的行为之前。业务规则 SSoT 在 `docs/`，本表只指路。

| 任务 | 先读 |
|---|---|
| 产品定位 / TypeLess 对比 | `docs/product.md` |
| 实现或讨论任一功能 | `docs/features.md` |
| **录音 / 快捷键触发 / 转写 / 注入** 状态机与边界 | `docs/voice-input-flow.md` |
| 设计或改动快捷键 | `docs/hotkeys.md` |
| 历史记录 + SQLite schema | `docs/history.md` |
| 词条（代码里叫 dictionary）+ hints | `docs/dictionary.md` |
| 语言学习：译文面板 / 点词 / 朗读 / 学习字典 | `docs/language-learning.md` |
| 会议自动认人：声纹 / 说话人编号合并 / 学习与删除 | `docs/voiceprint.md` |
| 设置页任一项 | `docs/settings.md` |
| 数据流 / 本地存储 / 上传边界 | `docs/privacy.md` |
| 麦克风 / 辅助功能 / Wayland 等权限 | `docs/permissions.md` |
| 首次启动向导 | `docs/onboarding.md` |
| 计费 / 试用 / 账户（MVP 暂缓） | `docs/subscription.md` |
| 多 Provider / Adapter / 不登录可用 / 开源接入 | `docs/speech-providers.md` |
| AI 改写（AI_REFINE 模式） | `docs/ai-refine.md` |
| 云接口调用点 × 供应商能力矩阵（增删云接口必须同步） | `docs/cloud-endpoints.md` |
| 悬浮条 / 听写卡片的交互提示气泡 | `docs/hints.md` |
| 未落地的方案提案 | `docs/proposals/` |

新增、重命名或删除 `docs/*.md` 时同步此表。
