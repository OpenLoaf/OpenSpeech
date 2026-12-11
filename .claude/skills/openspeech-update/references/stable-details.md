# stable 发版分步细节

> SKILL.md §五（changelog）、§六（bump）、§八（publish 后验证）的展开，以及 §九 的 Common Mistakes 表。规则在 SKILL.md，这里放模板、命令与错误对照。

---

## changelog 路径与模板

路径：

```
docs/changelogs/
  └─ {version}/        # 例：0.2.5（不带 v 前缀，与 package.json.version 一致）
      ├─ zh.md         ← CI 优先读
      └─ en.md         ← 可选，zh.md 缺失时回退
```

模板：

```markdown
## v0.2.5

### 新增
- 一句用户能看懂的描述（不要写"refactor xxx Provider"这种内部术语）

### 改进
- ……

### 修复
- ……

### 已知问题（可选）
- ……
```

写素材：

```bash
git log $(git describe --tags --abbrev=0)..HEAD --oneline   # 上一个 tag 到 HEAD
git diff --staged --stat                                     # 本轮已暂存改动
```

**只写用户能感知的改动**（新功能、UI 变化、用户报过的 bug）。纯重构 / CI / 内部测试不要写进 changelog。

---

## `pnpm version` 做了什么

`pnpm version` 自动：

1. 改 `package.json.version`
2. 触发 `package.json.scripts.version` lifecycle → `node scripts/sync-version.mjs && git add src-tauri/Cargo.toml src-tauri/Cargo.lock`
   - `sync-version.mjs` 同步 `src-tauri/Cargo.toml [package].version` **和** `Cargo.lock` 里 openspeech 自身条目
   - `tauri.conf.json` 用 `"version": "../package.json"` 自动跟随
3. 自动 `git commit -m "0.x.y"` 把这两个文件提交
4. 自动打 annotated tag `v0.x.y`

**不要手改 Cargo.toml / Cargo.lock / tauri.conf.json 的版本号；不要 `npm version`，要 `pnpm version`。**

> 若 `pnpm version` 后 `git show --stat HEAD` 里没有 `Cargo.lock`，说明 lifecycle 没跑到（或 lock 本来就已对齐）；
> 自查：`grep -A1 '^name = "openspeech"$' src-tauri/Cargo.lock` 必须显示新版本号。

---

## Publish 后验证

```bash
# 1. /latest/download/ 应重定向到本次 tag
curl -sI https://github.com/OpenLoaf/OpenSpeech/releases/latest/download/latest.json | grep -i location

# 2. latest.json 6 个 platform key 齐全
curl -sL https://github.com/OpenLoaf/OpenSpeech/releases/latest/download/latest.json | jq '.platforms | keys'
# 期望：["darwin-aarch64","darwin-x86_64","linux-aarch64","linux-x86_64","windows-aarch64","windows-x86_64"]

# 3. R2 海外 + 腾讯云 CDN 两个 host 都 200，且 ETag 一致 = CDN 正确回源 R2
curl -sI https://openspeech-r2.hexems.com/latest.json  | grep -iE "(^HTTP|etag)"
curl -sI https://openspeech-cdn.hexems.com/latest.json | grep -iE "(^HTTP|etag|x-nws)"
```

任一返回 `Not Found` / 4xx → publish 或上传没成功；CDN 出 404 + cf-ray 同时有腾讯云 header
通常是回源 HOST 没改 R2 自定义域 —— 详见 `r2-cdn.md`「R2/CDN 相关 Common Mistakes」。

R2/CDN 全套验证（含二进制缓存命中、CN 用户分流诊断）、updater 日志路径、Tauri 2 产物格式注意点见
`r2-cdn.md` 和 `troubleshooting.md`。

### 验证客户端能收到更新

找一台装着旧版本 OpenSpeech 的机器：

- 重启应用 → boot 期 `main.tsx` 跑 `checkForUpdate()`，命中后自动下载替换
- 或：托盘菜单点「检查更新」→ 看到「发现新版本 vX.Y.Z」 toast

dev 模式 `import.meta.env.DEV === true` 跳过启动检查，只能托盘手动测。

---

## stable 流程 Common Mistakes

| 错误 | 正确做法 |
|---|---|
| **直接发后端没先发前端到 npm** | 按 SKILL.md §三「双仓顺序」，发后端前必须跑三方对齐检查 |
| 主仓 `git add src/...` 报 ignored | `src/` 是独立私仓（被主仓 `.gitignore`），src 改动**只能在 `cd src/` 下提交**，远程是 `OpenLoaf/OpenSpeech-Frontend` |
| npm publish 报 401/403/404 当成 npmjs 故障 | 99% 是 token 问题，参见 `frontend-npm.md` §五 |
| 普通 npm token publish 被卡 OTP | npm 平台**强制 scoped package publish 走 2FA**，长期解：用 **Granular Access Token + 勾上 "Bypass two-factor authentication (2FA)"** |
| `npm version` 替代 `pnpm version` | npm 不触发 `scripts.version` 的 pnpm lifecycle |
| `git push --tags` | **只推本次 tag**；孤儿 tag 会触发多余 CI 并抢 manifest 指针，先按 `troubleshooting.md`「孤儿 tag」清理 |
| 以为 draft 能挡住用户 | release job 已把 `latest.json` 传到 R2，走 R2 / CDN 的客户端 CI 跑完即可升级；要先验证只能走 `beta.md` |
| CI 跑完忘了 publish draft | `/latest/download/` 不解析 draft，只走 GitHub 兜底的客户端拿不到更新，Release 页也与 R2 不一致 |
| 删 tag 重打来重跑 CI | 用 `gh run rerun`；删 tag 会破坏 Release 历史 |
| 没验证 `latest.json` 的 6 个 platform key | 漏一个就有平台用户拿不到更新；CI 跑完 / publish 后立刻 `curl + jq` 验 |
| dev 模式测 updater | dev 跳过 `check()`，必须 release 包测；或托盘手动触发 |
