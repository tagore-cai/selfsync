# selfsync-worker

把 selfsync 跑在 Cloudflare Workers 上：完整的 Chrome/Chromium 同步协议、D1 存储、设备管理后台，以及内置的 FakeGaia 登录（Chromium 无需 Google 账号即可同步）。

**状态**：与原生 server 功能 parity，已用真实 Chrome 和 Chromium 端到端验证（书签、历史、扩展、设置等双向同步）。

## 目录

- [快速开始](#快速开始)
- [配置](#配置)
- [账户体系](#账户体系)
- [浏览器接入](#浏览器接入)
- [管理后台](#管理后台)
- [安全](#安全)
- [备份与回滚](#备份与回滚)
- [本地开发](#本地开发)
- [限制](#限制)

---

## 快速开始

前置：Cloudflare 账号、一个接入 Cloudflare 的域名、Node.js + Wrangler。

```bash
cd crates/sync-worker

# 1. 由示例生成真实配置（含域名和 D1 ID，此文件不会提交）
cp wrangler.example.jsonc wrangler.jsonc

# 2. 创建两个 D1 数据库，把输出的 database_id 填进 wrangler.jsonc
npx wrangler d1 create selfsync-prod
npx wrangler d1 create selfsync-staging

# 3. 建表（每个库一次；重复执行安全）
npx wrangler d1 execute selfsync-prod   --file=./schema.sql --remote
npx wrangler d1 execute selfsync-staging --file=./schema.sql --remote

# 4. 部署：先 staging，验证后再生产
npx wrangler deploy --env staging
npx wrangler deploy --env ""
```

部署后打开 `https://sync.<你的域名>/admin/login`，首次会显示"创建第一个管理员"——设置邮箱和密码。然后进 `/admin/`<u>`accounts`</u> 添加 Gaia 账户。服务端即就绪。

---

## 配置

`wrangler.jsonc` 由 `wrangler.example.jsonc` 复制而来，**已被 `.gitignore` 忽略**（真实域名/ID 不入库）。需要替换的占位符：

| 占位符                                   | 替换为                     |
| ------------------------------------- | ----------------------- |
| `example.com`                         | 你的真实域名（见下方规划）           |
| `REPLACE_WITH_PROD_D1_DATABASE_ID`    | `d1 create` 输出的 prod ID |
| `REPLACE_WITH_STAGING_D1_DATABASE_ID` | 同上，staging ID           |

D1 binding 名代码会自动兼容 `selfsync_prod`（生产）和 `DB`（示例模板/staging）——两种都能工作，按你的配置自动选。

**域名规划**（两个子域，一个 Worker）：

| 子域                                        | 用途                                                   |
| ----------------------------------------- | ---------------------------------------------------- |
| `sync.<域名>`                               | `/command` 同步、`/admin` 管理后台                          |
| `auth.<域名>`                               | FakeGaia 登录（`/signin/*`、`/oauth2/*`、`/ListAccounts`） |
| `sync-staging.<域名>` / `auth-staging.<域名>` | staging 环境（独立 Worker + 独立 D1）                        |

DNS 和证书由 Cloudflare Custom Domain 自动配置，无需手动管理。

---

## 账户体系

两套身份，**互不混用**：

| 身份      | 存储           | 用途                                      |
| ------- | ------------ | --------------------------------------- |
| 管理员     | `admins` 表   | 只登录 `/admin` 管理后台，不参与同步                 |
| Gaia 账户 | `accounts` 表 | Chromium 登录 FakeGaia，每个 email 是独立同步数据空间 |

- 管理员首次访问 `/admin/login` 自助创建；之后在 `/admin/accounts` 增删改 Gaia 账户。
- 密码用 PBKDF2-SHA512 + 随机 salt 存哈希；会话是 HMAC 签名的无状态 cookie，admin/gaia 用不同签名 kind。
- 同一 Gaia email 在多台设备共享一份数据；不同 email 完全隔离。
- 管理员不直接读用户的同步内容（protobuf blob，且密码类数据端到端加密）。

**生产前务必设置会话密钥**：当前 `SESSION_SECRET` 是编译期 `option_env!`，默认有开发常量。在构建环境注入真实随机值后重新 `worker-build`，否则可伪造 admin cookie。

---

## 浏览器接入

### Chrome（简单，需 Google 账号登录）

```bash
google-chrome-stable --sync-url=https://sync.<你的域名>
```

用已登录 Google 账号的 profile 打开并开启同步。登录只用于建立身份，同步内容走你的服务器。

### Chromium（完全脱离 Google，推荐隐私场景）

```bash
chromium --user-data-dir=$HOME/.selfsync-chromium \
  --sync-url=https://sync.<你的域名> \
  --gaia-url=https://auth.<你的域名> \
  --google-apis-url=https://auth.<你的域名> \
  --lso-url=https://auth.<你的域名> \
  --oauth2-client-id=1234 --oauth2-client-secret=2345
```

然后：

1. 打开 `chrome://settings/syncSetup` → 点登录 → 跳转到 FakeGaia 登录页。
2. 输入在 `/admin/accounts` 添加的 Gaia 账户邮箱 + 密码。
3. 回到设置页点"以 `<email>` 的身份继续"（Dice consent）。
4. `chrome://sync-internals` 应显示 `Transport State=Active`、`Server URL=https://sync.<你的域名>/`。

**确认同步在工作**：`chrome://sync-internals` → Traffic Log 有 Commit/GetUpdates 记录；或服务端 `wrangler tail` 看到 `POST /command` 200。

> ⚠️ **不要用已同步过 Google 的日常 profile 连这个新服务器**：birthday 不匹配（`z00000167-...` vs `ProductionEnvironmentDefinition`）会触发 initial merge 重置，用服务器上的少量数据覆盖本地全部书签。测试一律用全新的 `--user-data-dir`。真实数据通常在 `chrome.google.com/sync` 云端完好，用全新 profile 重新登录 Google 即可恢复。

---

## 管理后台

登录 `https://sync.<你的域名>/admin`：

| 页面                | 功能                                       |
| ----------------- | ---------------------------------------- |
| `/admin`（设备与用户）   | 查看设备/账号；批准或拉黑设备；开关"新设备需要审批"；设备上限（1-1000） |
| `/admin/accounts` | 增删改 Gaia 同步账户（邮箱 + 密码）                   |
| `/admin/login`    | 管理员登录 / 首次创建                             |

- **设备审批**：默认关闭（新设备自动批准）。开启后新设备进"待审批"，浏览器收到 `TRANSIENT_ERROR` 自动重试，点"批准"后下次重试恢复。
- **设备上限**：默认 20，只计"已批准 + 待审批"，拉黑不占额度。
- **改 Gaia 密码**：`/admin/accounts` 同邮箱重新提交 + 新密码；密码留空则保留原密码。

---

## 安全

- `/command`、`/healthz` 无认证：sync 协议本身无认证，且 sync engine 不会跟随 302 去登录页，因此**不能**给这些端点加 Cloudflare Access。 protection 靠"知道 URL 的人才能同步"，要更强请置于 Zero Trust 之后。
- `/signin/*`（FakeGaia 登录）同样不能加 Access——登录跳转完成不了交互式登录。
- `/admin/*` 有邮箱+密码登录；可选叠加 Cloudflare Access 作为第二层。
- 不要把 D1 数据库、备份、`SESSION_SECRET`、真实 `wrangler.jsonc` 提交到 git。

---

## 备份与回滚

```bash
# 备份（D1 是 SQLite）
npx wrangler d1 export selfsync-prod --remote --output=backup.sql

# 查看版本 / 回滚（生成 100% 流量的新 deployment）
npx wrangler deployments list
npx wrangler rollback <VERSION_ID>
npx wrangler rollback <VERSION_ID> --env staging

# D1 数据恢复（Time Travel：付费 30 天 / 免费 7 天）
npx wrangler d1 time-travel restore selfsync-prod --timestamp=<ISO8601>
```

约束：只能回滚最近 100 个 / 30 天内的版本；回滚不改 bindings 或 D1 schema，改过表结构需手动恢复数据。

---

## 本地开发

```bash
# 前置：wasm32-unknown-unknown target、worker-build 0.9、wrangler

# 终端 1：本地 dev
cd crates/sync-worker && npx wrangler dev --local --port 8787

# 终端 2：全新 state 时初始化 schema
npx wrangler d1 execute selfsync-prod --local --file=./schema.sql

# 类型检查 / 部署包校验（仓库根）
cargo check -p selfsync-worker --target wasm32-unknown-unknown
cd crates/sync-worker && npx wrangler deploy --dry-run
```

**协议测试**（15 项断言）：用生成的 protobuf 类型构造请求，覆盖 healthz、用户初始化、COMMIT、GET_UPDATES 往返、设备审批等。

```bash
# 生成用例（仓库根）
PROTOC=$(find ~/.cargo/registry/src -path '*protoc-bin-vendored-macos-x86_64*/bin/protoc' | head -1) \
  PROTOC="$PROTOC" cargo run -p selfsync-server --bin gen_cases -- encode crates/sync-worker/test-cases test@example.com
# 跑测试（dev 需已启动）
bash crates/sync-worker/test-local.sh
```

测试脚本假设干净 D1 state；重复运行前需清 `.wrangler/state` 并重启 dev + 重新初始化 schema。

**导入已有书签**：不要直接写 D1（specifics 是 protobuf 且 version/id_string 需与浏览器 tracker 一致）。用全新隔离 profile + CDP 的 `chrome.bookmarks.create()` 批量注入，让 Chrome 自己走 COMMIT 上传——实测 876 个约 30 秒落库。脚本见 `import-bookmarks.js`。

---

## 限制

- COMMIT 冲突检测读取该用户全部实体（正确但非最优；数据量大时应按 `id_string` 过滤）。
- Workers Free 的 10ms CPU 不够（scrypt/pbkdf2 在用户初始化时执行），需 Workers Paid（默认 30s）。
- SeaORM 依赖固定在 git commit `84f933d`（`proxy` feature 尚未进入 crates.io 正式版）。
- FakeGaia 的 Dice 流程是实验性的，Chromium 版本间行为可能不同（162 验证通过；142+ 改过 OAuth）。
- Edge 的 IMPLICIT Nigori 路径未用真实 Edge 验证。

---

来源（Cloudflare 官方文档，2026-12-21 核实）：[Limits](https://developers.cloudflare.com/workers/platform/limits/) · [Rust](https://developers.cloudflare.com/workers/languages/rust/) · [D1](https://developers.cloudflare.com/d1/platform/limits/) · [Custom Domains](https://developers.cloudflare.com/workers/configuration/routing/custom-domains/) · [Environments](https://developers.cloudflare.com/workers/platform/environments/) · [Access](https://developers.cloudflare.com/workers/configuration/cloudflare-access/) · [Rollbacks](https://developers.cloudflare.com/workers/versions-and-deployments/rollbacks/)
