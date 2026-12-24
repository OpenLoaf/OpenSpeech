# 前端 npm 包发布（必读，否则发的版本会"空版本"）

> 后端发版前，前端 npm 包必须先到 npm registry，否则 CI 在 `pnpm install --frozen-lockfile` 时会拿到老 frontend 包，构出来的 desktop 就是个**空版本**。

---

## 一、架构关系

OpenSpeech 桌面端实际由两部分组成，分属**两个 git 仓**：

| 部分 | 路径 | git 仓 | 角色 |
|---|---|---|---|
| 后端 / 打包配置 | 主仓根（`src-tauri/`、`package.json`、`docs/`） | `OpenLoaf/OpenSpeech`（GitHub 公开） | Tauri 配置、Release CI、changelog |
| 前端代码 | `src/`（被主仓 `.gitignore` 忽略） | `OpenLoaf/OpenSpeech-Frontend`（GitHub 私有） | React 代码、UI、`@openloaf/openspeech-frontend` npm 包源 |

**关键事实**：

- 主仓 `package.json.devDependencies."@openloaf/openspeech-frontend"` 锁定的是一个 **npm 版本号**，不是本地 `src/` 路径
- CI 跑构建时拉的是 **npm registry 上的 frontend 包**（通过 lockfile 锁定），不会读 `src/` 目录
- 因此 **`src/` 改了不发 npm，后端发版构建出来的 bundle 还是用老 frontend**

---

## 二、铁律：发版顺序

```
① 在 src/ 改前端代码
   ↓
② src/package.json bump（手改或 npm version）
   ↓
③ 在 src/ 推 tag v<版本> → GitHub Actions 自动发布 → npm registry 出现 @openloaf/openspeech-frontend@N+1
   ↓
④ 主仓 package.json 把 devDependencies."@openloaf/openspeech-frontend" 改成 N+1
   ↓
⑤ 主仓 pnpm install → pnpm-lock.yaml 同步锁到 N+1
   ↓
⑥ 主仓 git commit（含 package.json + pnpm-lock.yaml + 本轮所有 src-tauri 改动）
   ↓
⑦ 主仓 pnpm version patch → 自动 bump + tag
   ↓
⑧ git push origin main + git push origin v0.x.y → CI
   ↓
⑨ CI 跑 pnpm install --frozen-lockfile，拿到正确的 frontend N+1 → 打包 → 上传
   ↓
⑩ publish draft Release
```

**顺序搞反的后果**：用户更新到 v0.x.y 后看到的还是老前端，所有 changelog 承诺都没生效。
**补救只能 bump 到 0.x.y+1 重发**（参见末尾「补救方案」）。

---

## 三、发布凭据：Trusted Publishing（2026-12-24 起）

前端包由 `OpenSpeech-Frontend` 仓的 `.github/workflows/publish.yml` 发布，用 OIDC 短期凭据，**本机和 GitHub 都不存 npm token**。
npm 在 2027 年 1 月停用可免 2FA 直接发布的 token，不要再退回「生成 bypass-2FA token + 本机 publish」。

npm 包设置（<https://www.npmjs.com/package/@openloaf/openspeech-frontend/access>）里登记的 Trusted Publisher：

| 项 | 值 |
|---|---|
| Organization / Repository | `OpenLoaf` / `OpenSpeech-Frontend`（区分大小写） |
| Workflow filename | `publish.yml` |
| Environment | 空 |
| Allowed actions | `npm publish`（新建时默认不勾，不勾只能 stage，要人工批准） |

- 上面任何一项变了（仓库改名、workflow 改文件名），都要在 npm 上**删掉重建**，已有的不能改。
- **重建后 2 天内必须成功发布一次，否则作废**。没有要发的版本时，用 `x.y.z-ci.N` 这种版本验证：单独拉一份仓库改版本号、打 tag、只推 tag，会进 `ci` dist-tag，不影响 `latest` / `beta`。
- `src/package.json` 的 `repository.url` 必须指向该仓库，npm 会核对。

---

## 四、标准 publish 流程（src/ 私仓内）

```bash
cd src/

# ① 看 src/ 私仓状态
git status
git log --oneline -3

# ② bump src/package.json 版本（必须和主仓即将发的版本号一致）
#   假设主仓即将发 0.2.40
node -e "const p=require('./package.json');p.version='0.2.40';require('fs').writeFileSync('./package.json',JSON.stringify(p,null,2)+'\n')"
# 或：手动编辑 src/package.json 把 "version" 改成 0.2.40

# ③ 提交 src 私仓累计改动
git add -u
git add <new-files>
git commit -m "chore(release): 0.2.40 — <简要说明>"
git push origin main

# ④ 打 tag 触发自动发布（tag 必须等于 v + package.json 版本，不等会直接失败）
git tag -a v0.2.40 -m "v0.2.40" && git push origin v0.2.40
gh run list --repo OpenLoaf/OpenSpeech-Frontend --limit 1     # 约 1 分钟跑完

# ⑤ 等 npm 真的能查到（发布成功后还要处理几分钟，2026-12-24 实测约 4 分钟，期间查询是 404）
npm view @openloaf/openspeech-frontend@0.2.40 version --prefer-online --registry https://registry.npmjs.org
```

> dist-tag 由版本号决定：正式版 → `latest`，`-beta.N` → `beta`。构建和测试都在 CI 上从干净的仓库跑，**`src/` 里的代码不能引用外层主仓的文件**（如 `../../package.json`），本机能过、CI 会失败。

---

## 五、Publish 错误诊断速查

| 错误 | 含义 | 处理 |
|---|---|---|
| CI 的 Publish 步骤报 `404 Not Found - PUT /@openloaf%2f...` | npm 没匹配到 Trusted Publisher：没建 / 已过期 / 仓库名或文件名不一致 / 没勾 `npm publish` | 对照 §三 的表核对；修好后 `gh run rerun <id> --failed --repo OpenLoaf/OpenSpeech-Frontend` |
| CI 报 `tag ... does not match package.json version` | 忘了 bump 或 tag 打错 | 改对版本后重新打 tag |
| `npm error EPUBLISHCONFLICT` / `cannot publish over the previously published versions` | 这个版本号已经发过了 | 改 `src/package.json` bump 一档再试 |
| `npm ERR! 404` 在 `pnpm install` 时（主仓） | 主仓 package.json 引用了 npm 上还不存在的 frontend 版本 | 顺序搞反了，**先回到 src/ 推 tag 发布**，再回主仓 `pnpm install` |
| 在 `src/` 下跑 pnpm 却打出 `Scope: all 2 workspace projects`，随后 `ERR_PNPM_ABORTED_REMOVE_MODULES_DIR_NO_TTY` / `ERR_PNPM_IGNORED_BUILDS`，且主仓 `pnpm-workspace.yaml` 被塞进 `allowBuilds:` 占位行 | `src/` 没有自己的 `pnpm-workspace.yaml`，pnpm 向上找到主仓 workspace root，把 `prepublishOnly` 里的 `pnpm install` 当成**主仓**安装在跑（还会因 pnpm 大版本与 `node_modules/.modules.yaml` 记录的不一致要求 purge） | `src/` 里的 pnpm 命令一律加 `--ignore-workspace`；事后 `git checkout -- pnpm-workspace.yaml` 还原主仓被误改的配置 |
| 本机 `pnpm --version` 与 `node_modules/.modules.yaml` 里 `packageManager` 大版本不一致（如 10.x vs 11.x） | corepack shim 跟随 Node 版本切换，pnpm 10 / 11 store 目录不同（`store/v3` vs `store/v11`），互相看到对方装的 node_modules 就要求 purge | 用与 `.modules.yaml` 一致的版本：`corepack pnpm@<ver> ...`（缓存在 `~/.cache/node/corepack/v1/pnpm/`）；只需改 lockfile 时用 `pnpm install --lockfile-only` 不碰 node_modules |

---

## 六、Pre-flight：版本一致性检查（发后端前必跑）

每次发后端版本之前，必须确认前端已经在 npm 上：

```bash
# 主仓里跑
NPM_VER=$(node -p "require('./package.json').devDependencies['@openloaf/openspeech-frontend']")
LOCK_VER=$(grep -A 1 "'@openloaf/openspeech-frontend':" pnpm-lock.yaml | grep specifier | head -1 | awk '{print $NF}')
REMOTE_VER=$(npm view @openloaf/openspeech-frontend version --registry https://registry.npmjs.org 2>/dev/null)

echo "主仓 package.json 引用: $NPM_VER"
echo "pnpm-lock.yaml 锁定:    $LOCK_VER"
echo "npm registry 最新:      $REMOTE_VER"

# 三者应该相等。其中任何一个不匹配都不能发后端。
[ "$NPM_VER" = "$LOCK_VER" ] && [ "$LOCK_VER" = "$REMOTE_VER" ] \
  && echo "✅ 一致，可以发后端" \
  || echo "❌ 不一致，先把前端发版顺序补齐"
```

`prepublishOnly` 拉 `--frozen-lockfile` 时如果 lockfile 锁的版本和 package.json 引用的不一致会直接 fail，但 lockfile 锁的版本与 **npm registry 最新版本** 不一致 CI 不会主动报错——会成功构建出**带老前端的 desktop bundle**。**所以必须三方对齐**。

---

## 七、补救方案：发现刚发的版本里前端是老的

**症状**：用户升级到 v0.x.y 后看到的还是旧 UI / 旧 bug，本版 changelog 列的修复一个都没生效。

**根因**：构建时 lockfile 锁的 `@openloaf/openspeech-frontend` 不是最新版本。

**补救流程（推荐 bump 重发，不要撤回）**：

1. 先去 npm 把正确的 frontend 版本发出去（参见 §四）
2. 主仓改 `package.json.devDependencies."@openloaf/openspeech-frontend"` 到正确版本
3. 主仓 `pnpm install`
4. 写 `docs/changelogs/0.x.y+1/zh.md`，开头**明确说明**「上一版 0.x.y 是个空版本，本版本才真正生效」
5. `pnpm version patch` → 0.x.y+1
6. `git push origin main && git push origin v0.x.y+1` → CI 重新构建
7. publish draft

**为什么不撤回**：用户拿到 0.x.y（含老前端）的客户端 updater 会判定「已是最新」不再更新；只有当 GitHub Release / R2 `latest.json` 指向更高版本号时，他们才会被推到正确版本。

---

## 八、未来自动化方向（TODO，不强制现在做）

人工跑「前端 publish → 主仓 bump → CI 构建」三步现在主要痛点：

- 容易忘了 bump 主仓 / 没跑 `pnpm install` / 顺序搞反

可优化方向：

- 在主仓 `release.yml` 第一步加 version 一致性预检（§六的检查脚本），不一致直接 fail-fast 不进入打包阶段
- 写一个 `scripts/bump-with-frontend.sh` 把「bump frontend → 等 npm 出现 → bump root 依赖 → install → 后端 bump」串成一条命令

未做之前**严格按 §二 的顺序手动跑**，不要凭印象跳步。
