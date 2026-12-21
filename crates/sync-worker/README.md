# selfsync-worker（Cloudflare Workers 移植）

把 selfsync 完整跑在 Cloudflare Workers 上：同步协议、设备管理页、D1 存储、预发布与回滚。

**快速导航**：[状态](#状态) · [部署步骤](#部署步骤生产变更需你明确授权后执行) · [使用手册](#使用手册日常操作) · [账户体系与 FakeGaia](#-chromium--内置-fakegaia完全脱离-google-的同步已验证) · [本地测试](#本地测试wrangler-dev) · [回滚](#回滚) · [故障排查](#六故障排查)

## 状态

**同步核心与原生 server 已完成 parity；真实 Chrome 和 Chromium 端到端均已验证通过。**

- Chrome：用已登录 profile + `--sync-url`，876 个书签导入成功。
- Chromium：用本 Worker 内置的 FakeGaia 登录（完全脱离 Google）+ `--sync-url`，实测 Chromium 162 完整闭环（登录 → sync engine 启动 → 书签上传 D1）。

已实现（与 sync-server 逐行对齐）：
- `#[event(fetch)]` 入口，`worker` crate 的 `axum` feature 直接调用 axum Router；protobuf 构建期复用 92 个 `.proto`，线格式一致。
- D1 → SeaORM 桥接（`d1bridge.rs`，基于 SeaORM 官方 proxy 示例，修复 BLOB 绑定）。
- `/command` 及两个别名路由：COMMIT / GET_UPDATES 分派、birthday mismatch、ClientCommand / ChipBag、错误码语义。
- **原子 COMMIT**：SeaORM 读现状 + D1 `batch()` 一次性提交所有 entity 写入与 `next_version`（整批回滚，无半应用状态）；version 冲突检测、id_map 父 id 解析、server_id 生成。
- **GET_UPDATES**：progress token、分页、progress marker、encryption_keys 决策。
- **新用户初始化**：Nigori（Chromium=KEYSTORE / Edge=IMPLICIT）、permanent bookmarks（Edge 第 5 个 folder）、固定 store_birthday。
- **设备审批 / 上限**：`?client_id=` 设备准入、pending/rejected、设备上限、审批开关（写入发生在用户创建之前）。
- **Admin 页面**：askama SSR（中英双语）挂在 `/admin/*`，含设备批准/拉黑/删除、审批开关、设备上限；同源 POST 校验。
- gzip 请求解压、请求日志、trailing-slash 规范化（与原生中间件一致）。
- **内置 FakeGaia**（`fake_gaia.rs`）：Dice 登录端点 + 登录表单，让 Chromium 无需 Google 账号即可用自建账户登录并同步到本 Worker。
- **统一账户体系**（`accounts.rs`）：管理员（`admins` 表，只管后台）与 Gaia 同步账户（`accounts` 表，用于 Chromium 登录）是分开的两套；管理员在 `/admin/accounts` 增删改 Gaia 账户。PBKDF2-SHA512 密码哈希 + HMAC 签名会话 cookie。首次访问 `/admin/login` 自助创建第一个管理员。

已知限制：
- COMMIT 冲突检测读取该用户全部实体（正确但非最优；数据量大时改为只查本批 `id_string`）。
- admin 有独立的邮箱+密码登录（见"账户体系"）；Cloudflare Access 是可选的第二层，不是必需。

## 构建与验证

前置：`wasm32-unknown-unknown` target、`worker-build 0.9`、`wrangler`。
`protoc` 无需系统安装（`protoc-bin-vendored`）；wasm 的 `getrandom` 由 `.cargo/config.toml` + Cargo feature 处理。

```bash
cargo check -p selfsync-worker --target wasm32-unknown-unknown
cd crates/sync-worker && npx wrangler deploy --dry-run
```

已验证：`cargo check` / `worker-build --release` / `wrangler deploy --dry-run` 均通过；
Upload 2.44 MiB / gzip 666 KiB（限额 64 MiB）；D1 / Assets / 变量 binding 正确识别；原生 server `cargo check` 无回归。

## 安全模型（重要）

sync 协议**没有认证**，而且 Chromium/Edge 的 sync engine 不会跟随 302 去 Access 登录页，
所以 **`/command` 等同步端点不能用 Cloudflare Access 的交互式登录保护**。这跟原生 server
"anything that can reach the port can read your data" 的设计一致——它本来就是给 LAN/Tailscale 用的。

- **`/admin/*` 有自己的邮箱+密码登录**（首次访问自助创建管理员）；可选再叠加 Cloudflare Access 作为第二层。
- **`/command`、`/healthz` 保持无 Access**：靠"知道 URL 的人才能同步"这一弱保护。
  要更强保护，只能放在 Zero Trust / 私有网络之后（见"公网暴露"一节）。
- **`/signin/*`（FakeGaia 登录）不能加 Access**：Chromium 的登录跳转完成不了交互式登录。

## 部署步骤（生产变更，需你明确授权后执行）

1. 建 D1 数据库并填 ID 到 `wrangler.jsonc`（`<...>` 是占位符，务必替换）：
   ```bash
   npx wrangler d1 create selfsync-prod
   npx wrangler d1 create selfsync-staging
   ```
2. 初始化 schema（Workers 不跑 `Migrator::up`，每个库执行一次）：
   ```bash
   npx wrangler d1 execute selfsync-prod   --file=./schema.sql --remote
   npx wrangler d1 execute selfsync-staging --file=./schema.sql --remote
   ```
3. 自定义域名：先 `cp wrangler.example.jsonc wrangler.jsonc`，把里面的
   `example.com` 占位符换成你的真实域名（域名需接入 Cloudflare zone），
   `REPLACE_WITH_*` 换成 `d1 create` 输出的 ID。`wrangler.jsonc` 含真实信息，
   已在 `.gitignore` 中，不会提交。域名规划：
   - `sync.<你的域名>` — 同步 + admin 后台
   - `auth.<你的域名>` — FakeGaia 登录
   - staging 对应 `sync-staging.<你的域名>` / `auth-staging.<你的域名>`
4. **账号初始化**：部署后访问 `https://sync.example.com/admin/login`，首次会显示
   "创建第一个管理员"——设置邮箱+密码。然后进 `/admin/accounts` 添加 Gaia 账户
   （每个账户的 email 决定其同步数据归属）。
5. 先部署 staging，验证后再 production：
   ```bash
   npx wrangler deploy --env staging
   npx wrangler deploy --env ""
   ```
6. 浏览器接入（Chrome 用已登录 profile；Chromium 用内置 FakeGaia）：
   ```bash
   # Chrome（用已登录 Google 账号的 profile）
   google-chrome-stable --sync-url=https://sync.example.com

   # Chromium（完全脱离 Google，用自建 FakeGaia）
   chromium --user-data-dir=/tmp/xxx \
     --sync-url=https://sync.example.com \
     --gaia-url=https://auth.example.com \
     --google-apis-url=https://auth.example.com \
     --lso-url=https://auth.example.com \
     --oauth2-client-id=1234 --oauth2-client-secret=2345
   ```
   打开 `chrome://sync-internals` 确认 Sync Service URL；Chromium 首次需在
   `chrome://settings/syncSetup` 登录并点"以 <email> 的身份继续"。设备审批默认关闭
   （自动批准），如需开启去 `/admin` 管理页。
7. **（可选）Cloudflare Access**：可给 `sync.example.com/admin/*` 加 Access 作为
   admin 密码之外的第二层。绝不要给 `/command` 或 `/signin/*` 加 Access——浏览器
   sync engine 和登录跳转都完成不了交互式登录。

## 使用手册（日常操作）

### 一、从零到能用（生产环境完整流程）

```bash
# 1) 建库（各一次），把输出的 database_id 填进 wrangler.jsonc
npx wrangler d1 create selfsync-prod
npx wrangler d1 create selfsync-staging

# 2) 建表（各一次；重复执行安全，都是 CREATE IF NOT EXISTS）
npx wrangler d1 execute selfsync-prod   --file=./schema.sql --remote
npx wrangler d1 execute selfsync-staging --file=./schema.sql --remote

# 3) 部署（先 staging 验证，再生产）
npx wrangler deploy --env staging
npx wrangler deploy --env ""

# 4) 初始化管理员：浏览器打开 https://sync.example.com/admin/login
#    首次显示"创建第一个管理员" → 填邮箱 + 密码
# 5) 添加 Gaia 账户：登录后进 /admin/accounts → 填邮箱 + 密码 → 添加
```

至此服务端就绪。域名 DNS/证书由 Cloudflare Custom Domain 自动配置，无需手动管证书。

### 二、管理员日常操作

登录 `https://sync.example.com/admin`（邮箱密码是第 4 步设的），三个页面：

| 页面 | 功能 |
|---|---|
| `/admin`（设备与用户） | 看所有设备/账号；批准或拉黑设备；开关"新设备需要审批"；设置设备上限（1-1000） |
| `/admin/accounts` | 增删改 Gaia 同步账户（邮箱 + 密码） |
| `/admin/login` | 登录 / 首次创建管理员 |

- **设备审批**：默认关闭（新设备自动批准）。开启后新设备进"待审批"，浏览器会收到 `TRANSIENT_ERROR` 并自动重试，你在页面点"批准"后下次重试即恢复。
- **设备上限**：默认 20，只数"已批准 + 待审批"，拉黑的设备不占额度。
- **拉黑设备**：状态变 `rejected`，即使关掉审批开关也不会放行。
- **改 Gaia 账户密码**：`/admin/accounts` 里同邮箱重新提交 + 新密码；密码留空则保留原密码。

### 三、多用户怎么用

每个 Gaia 账户（email）是**独立的数据空间**：
```
管理员 admin@example.com（只管后台，不参与同步）
 ├─ Gaia 账户 alice@example.com → Alice 的书签/历史/扩展（D1 中 user=alice）
 └─ Gaia 账户 bob@example.com   → Bob 的数据（D1 中 user=bob，与 Alice 完全隔离）
```
- 在 Alice 的 Chromium profile 用 `alice@example.com` 登录 → 只同步 Alice 的数据。
- Bob 用自己账户登录 → 拿到 Bob 的空间。同一账户在多台设备共享一份数据。
- 管理员**不能**直接读用户同步内容（书签等是 protobuf blob，且密码类数据端到端加密）。

### 四、浏览器接入（两种方式）

**方式 A：Google Chrome（简单，但需要 Google 账号登录）**
```bash
google-chrome-stable --sync-url=https://sync.example.com
```
用已有 Google 账号 profile 打开，开启同步即可。登录只用于建立身份，同步内容走你的服务器。

**方式 B：Chromium（完全脱离 Google，推荐隐私场景）**
```bash
chromium --user-data-dir=$HOME/.selfsync-chromium \
  --sync-url=https://sync.example.com \
  --gaia-url=https://auth.example.com \
  --google-apis-url=https://auth.example.com \
  --lso-url=https://auth.example.com \
  --oauth2-client-id=1234 --oauth2-client-secret=2345
```
然后：
1. 打开 `chrome://settings/syncSetup` → 点登录 → 跳到 `auth.example.com` 的登录页。
2. 输入你在 `/admin/accounts` 添加的 Gaia 账户邮箱 + 密码。
3. 回到设置页点"以 <email> 的身份继续"（Dice consent）。
4. `chrome://sync-internals` 应显示 `Transport State=Active`、`Server URL=https://sync.example.com/`。

**判断同步是否真的工作**：`chrome://sync-internals` → Traffic Log 有 Commit/GetUpdates 记录；或服务端 `wrangler tail` 看到 `POST /command` 200。

### 五、数据安全与备份

- **备份**：D1 是 SQLite，用 `npx wrangler d1 export selfsync-prod --remote --output=backup.sql`。
- **恢复**：Time Travel（付费 30 天 / 免费 7 天）见"回滚"章节。
- **会话密钥**：会话 cookie 用 `SESSION_SECRET` 签名，默认有开发用常量。生产必须注入：
  在 `wrangler.toml`/构建环境设置 `SESSION_SECRET`，或用 `wrangler secret put SESSION_SECRET`（注意当前实现是编译期 `option_env!`，需在**构建时**注入该环境变量后重新 `worker-build`）。
- **不要**把 D1 数据库、备份、或 `SESSION_SECRET` 提交到 git。

### 六、故障排查

| 症状 | 原因 / 处理 |
|---|---|
| `chrome://sync-internals` 显示 `Not signed in` | 未登录身份：Chrome 需登录 Google 账号；Chromium 需走 FakeGaia 登录页 |
| `Signed In, Not Consented for Sync` | 已登录但没点同意：去 `chrome://settings/syncSetup` 点"以 <email> 的身份继续" |
| Server URL 是 `clients4.google.com` | 启动参数没生效：确认命令行带 `--sync-url`，检查 `chrome://version` 的命令行 |
| 设备一直"待审批" | 去 `/admin` 点批准；刷新浏览器或重启使其重试 |
| `/admin` 跳登录页 | 正常（需登录）；首次会自动显示创建管理员表单 |
| 登录页报"邮箱或密码错误" | 用 Gaia 账户（`/admin/accounts` 里建的），不是管理员账户 |
| `POST /command` 404 | 确认 URL 尾斜杠已处理（代码里 fetch handler 有 normalize）；检查是否部署了最新版本 |
| GET_UPDATES 返回 `specifics=none` | D1 BLOB 解码问题，确认 `d1bridge.rs` 的 blob 分支存在 |

## 公网暴露的更强保护（可选）

如果要从公网安全访问但又担心 sync 端点无认证，正确做法不是 Access 交互登录，而是：
- 把域名放在 Cloudflare Zero Trust 之后，用设备证书 / mTLS 访问控制；或
- 继续用原生 server + Cloudflare Tunnel + Access（README 顶层方案），数据留在自己机器。

## 预发布环境

`wrangler.jsonc` 的 `[env.staging]` 是独立 Worker（`selfsync-worker-staging`），
独立 D1（`selfsync-staging`）、独立域名、`SELFSYNC_ENV=staging`。
bindings 和 env vars **不继承顶层**，必须逐项显式声明（已在配置中完成）。
admin 页面也在 staging 域名下，首次访问同样自助创建管理员（staging 的管理员与生产独立）。

## 回滚

```bash
npx wrangler deployments list                 # 查看版本
npx wrangler rollback <VERSION_ID>            # 生产：生成 100% 流量的新 deployment
npx wrangler rollback <VERSION_ID> --env staging
```

约束：
- 只能回滚到最近 100 个 / 30 天内的版本。
- **回滚不改 bindings 或 D1 schema**；若新版本改了表结构，回滚代码后需手动恢复数据。
- D1 数据恢复用 Time Travel（付费 30 天 / 免费 7 天）：
  ```bash
  npx wrangler d1 time-travel restore selfsync-prod --timestamp=<ISO8601>
  ```

## 本地测试（`wrangler dev`）

已写好协议级端到端测试，15 项断言全绿。生成器 `gen_cases` 用生成的 protobuf 类型构造合法请求，避免手写 wire format。

```bash
# 终端 1：启动本地 dev（首次 release 编译约 80s）
cd crates/sync-worker && npx wrangler dev --local --port 8787

# 终端 2：全新 state 时初始化 schema（dev 已在跑）
cd crates/sync-worker && npx wrangler d1 execute selfsync-prod --local --file=./schema.sql

# 生成测试用例（从仓库根）
PROTOC=$(find ~/.cargo/registry/src -path '*protoc-bin-vendored-macos-x86_64*/bin/protoc' | head -1) \
  PROTOC="$PROTOC" cargo run -p selfsync-server --bin gen_cases -- encode crates/sync-worker/test-cases test@example.com

# 跑测试
bash crates/sync-worker/test-local.sh
```

覆盖：healthz、新用户初始化（Nigori + 4 个 bookmark 文件夹、加密密钥下发）、COMMIT 写入、GET_UPDATES 书签 URL/标题完整往返、幂等初始化、admin 页面、设备审批拒绝。

> 测试脚本假设**干净的 D1 state**；重复运行前需 `rm -rf crates/sync-worker/.wrangler/state` 并重启 dev + 重新初始化 schema。

### 真实 Chrome 端到端：两种本地模式的实测结论

用 Chrome 159 + CDP 读 `chrome://sync-internals` 实测（非推测）：

| 启动方式 | Transport | Disable Reasons | Server URL | 数据去向 |
|---|---|---|---|---|
| 仅 `--sync-url=http://127.0.0.1:8787` | Disabled | **Not signed in** | `http://127.0.0.1:8787/`（已生效） | —（engine 不启动，dev 无请求） |
| `--enable-local-sync-backend --local-sync-backend-dir=...` | **Active** | **None** | **Uninitialized** | 本地磁盘 `profile.pb`（LoopbackServer），**不走 HTTP** |

关键事实：
- `--sync-url` 确实被 Chrome 接受（sync-internals 里 Server URL 正确），但**这条路径要求登录**——Chromium 在 `GetSyncServiceURL()` 里只读 URL，signin 检查是另一套逻辑。不登录则 `Transport State=Disabled`。
- Chromium 确实有不需要登录的本地同步（代码审查原文："Allow sync start without sign-in if the local sync backend is on"），但它是给漫游用户配置用的，**写本地磁盘，不发给 `--sync-url`**。二者互斥，无法用"本地账户 + 不登录"把数据发到本 Worker。
- 实测 `Sync Feature Enabled=false` 时即使 transport active 也不产生数据；开启 sync feature 仍需登录。

**结论**：要让真实 Chrome 把数据同步到 selfsync-worker，必须用已登录 Google 账号的 profile + `--sync-url`（登录只用于建立身份，同步内容走你的服务器，Google 拿不到）。

### 浏览器选择：Chrome 或 Chromium + 自建 FakeGaia（本 Worker 内置）

- **Chromium 无法登录 Google 账号**（2026 年现状）：Chromium 构建缺 Google OAuth client ID/secret，且 Google 从服务器侧限制了 token 签发——个人自建 key 从 Chromium 142 起被拒，Chromium 开发者在邮件列表明确回复"这是预期行为"。**别在注入 Google key / 换 flag 上浪费时间。**
- **但 Chromium 可以用自建登录服务器**：本 Worker 内置了 FakeGaia（`src/fake_gaia.rs`）。Chromium 支持用 `--gaia-url` / `--google-apis-url` / `--lso-url` 把认证栈指向你自己的服务器，登录身份由你控制，完全不碰 Google。实测 Chromium 162 走通完整闭环（见下）。
- **`--enable-local-sync-backend` 不能对接本 Worker**：源码 `loopback_server.cc` 确认它是进程内同步服务器模拟——实体存内存 `EntityMap`，状态用 `sync_pb::LoopbackServerProto` 序列化到**本地文件**，`HandleCommand()` 直接收发 protobuf 对象（返回的 `net::HTTP_OK` 只是模拟状态码）。构造函数只收本地文件路径 + 写入 task runner，**没有任何远程 URL 参数**，无法连接 HTTP 服务器。别走这条路。

### ✅ Chromium + 内置 FakeGaia：完全脱离 Google 的同步（已验证）

本 Worker 在根路径提供 FakeGaia 端点：`POST /ListAccounts`、`GET /signin/chrome/sync`（未登录时显示登录表单）、`POST /signin/submit`、`GET /enable_sync`、`POST /oauth2/v4/token` 等。

**账户体系是分开的两套**（D1 的 `admins` 和 `accounts` 表）：
- **管理员**（`admins`）：只登录 `/admin` 管理后台，不参与同步。首次访问 `/admin/login` 时若表为空，会显示"创建第一个管理员"表单自助 bootstrap。
- **Gaia 账户**（`accounts`）：由管理员在 `/admin/accounts` 增删改，用于 Chromium 登录 FakeGaia。每个账户的 email 决定其同步数据归属（selfsync 的 user identity）。密码用 PBKDF2-SHA512 + 随机 salt 存哈希；会话是 HMAC 签名的无状态 cookie（admin 和 gaia 用不同 kind，不能混用）。

实测成功（Chromium 162 快照 + 本地 dev）：
```bash
chromium \
  --user-data-dir=/tmp/chromium-fakegaia-test \
  --gaia-url=http://127.0.0.1:8787/ \
  --google-apis-url=http://127.0.0.1:8787/ \
  --lso-url=http://127.0.0.1:8787/ \
  --sync-url=http://127.0.0.1:8787/ \
  --oauth2-client-id=1234 --oauth2-client-secret=2345
```
1. 管理员先在 `/admin/login` 创建自己，再进 `/admin/accounts` 添加 Gaia 账户（如 `me@example.com` + 密码）。
2. Chromium 启动后打开 `chrome://settings/syncSetup` → 登录，会跳到 FakeGaia 登录页，输入 Gaia 账户。
3. 登录成功后点 **"以 me@example.com 的身份继续"**（Dice consent，`chrome://signin-internals` 显示 `Signed In, Not Consented for Sync`）。
4. `Transport State=Active`，dev 日志出现 `POST /command?client=Chromium&client_id=<GUID>` 全 200；D1 写入 `email=me@example.com` 的设备与实体。

**注意**：
- FakeGaia 的 Dice 流程是实验性的，Chromium 版本间行为可能不同（162 验证通过；142+ 改过 OAuth）。
- 本地 dev 是 HTTP 即可走通；生产部署到 Cloudflare 后天然 HTTPS。
- **会话密钥**：生产环境务必在 `Cargo.toml`/build 时注入 `SESSION_SECRET`（`option_env!`），否则用内置 dev 默认值——多用户场景建议改掉。
- 多用户隔离靠不同 Gaia 账户 email；同一 email 在不同设备共享一份数据。

### ⚠️ 严重警告：绝不要用已同步过 Google 的旧 profile 连新空服务器

这是实测踩过的大坑（恢复了几个小时）：把**已登录 Google 且有真实数据的 profile** 用 `--sync-url` 指向一个**全新空服务器**，Chrome 会因为 birthday 不匹配（`z00000167-...` vs `ProductionEnvironmentDefinition`）判定"数据空间不同"，触发 initial merge 重置，**用服务器上的少量数据覆盖本地全部书签**。

- 这不是 Worker 代码的 bug：逐行 diff 确认 get_updates / init / commit / progress / birthday 检查与原生 selfsync-server 完全一致，原生 server 同样会这样。
- 这是 selfsync 方案的已知行为：顶层 FAQ 明确写"重置数据库后用全新 Profile 测试，确认后再决定老 Profile 要不要重置（清掉本地同步数据）"。
- **正确测试姿势**：只用全新 profile（`--user-data-dir=/tmp/...`）连 selfsync。绝不碰日常 profile。
- 真出事了：Google 云端数据通常在 `chrome.google.com/sync` 完好保留，用**全新 profile 重新登录 Google 同步**即可恢复；不要在污染的旧 profile 上切回，否则可能把空状态反向推上云端。

### ✅ 真实 Chrome 端到端已验证（用全新数据，勿用日常 profile）

用一个已登录的 profile + 全新空 dev 实测（**注意：验证同步链路可行，但代价是该 profile 本地数据被服务器状态覆盖**）：
- dev 日志持续出现真实请求 `POST /command?client=Google+Chrome&client_id=<真实GUID>`，全部 200。
- D1 从 1 用户 / 6 实体 / 1 设备 → **2 用户 / 242 实体 / 3 设备**（扩展、历史等入库）。
- 数据类型分布：ExtensionSetting 175、Extension 42、Bookmark 10、Session 8、History 7、Preference 4、Nigori 2、DeviceInfo 1——协议解析正确。
- 真实书签 `specifics` BLOB 解码出 `chrome-extension://.../index.html` URL、PNG favicon、guid，BLOB 往返成立。

启动命令：`google-chrome-stable --user-data-dir=/tmp/selfsync-test --sync-url=http://127.0.0.1:8787`。**仅供全新测试 profile 使用**，不要拿它启动日常 profile。从沙箱 shell 无法操作桌面 GUI（osascript 被拦），退出/登录需用户手动完成。

### ✅ 干净隔离 profile 的完整双向验证（推荐复现方式）

用一个**全新 profile**（`--user-data-dir=/tmp/selfsync-clean-test` + `--sync-url=http://127.0.0.1:8787` + `--remote-debugging-port=9223`），登录后实测：
- `Transport State=Active`，Server URL 正确，dev 请求全 200。
- **客户端→服务器**：用 CDP `chrome.bookmarks.create()` 注入书签 `SelfSync Worker Test`，15 秒内出现在 D1（data_type_id=32904，specifics 含完整 URL+标题）→ COMMIT 写库路径验证通过。
- **服务器→客户端**：全新空 profile 从服务器拉取已有实体；历史记录（963985）、会话（50119）等持续双向同步。
- 删除语义：D1 保留 `deleted=1` 的 tombstone 行（与原生一致）。
- 全程**不碰日常 profile**（876 书签始终完好）。

这是推荐的验证姿势：隔离 profile + CDP 自动化，零风险、可复现。

### 如何把现有 Chrome 书签导入 selfsync

**正确做法：用全新隔离 profile + CDP 批量注入，让 Chrome 自己走 COMMIT 上传。** 不要直接改 D1 表（specifics 是 protobuf 二进制，手写容易出错，且 version/id_string 需与 Chrome 的 tracker 一致）。

实测可行的流程（已成功导入 876 个书签）：
1. 用全新 profile + `--sync-url` 启动 Chrome 并登录（见上文隔离 profile 方案），等 sync 到 Active。
2. 从源 profile 的 `AccountBookmarks` JSON 读出书签（递归遍历 roots 的 children，取 `type=url` 的 `name`/`url`）。
3. 用 CDP attach 到 `chrome://bookmarks`，在页面里跑 `chrome.bookmarks.create()` 分批注入（每批 40 个）。
4. Chrome 自动 nudge sync，COMMIT 把实体写进 D1。实测 876 个约 30 秒全部落库。
5. 验证：`SELECT COUNT(*) FROM sync_entities WHERE data_type_id=32904 AND deleted=0`，抽查 `hex(substr(specifics,1,80))` 确认 URL 在 protobuf 里。

脚本：`/tmp/cdp-import-bookmarks.js`（注入）+ 书签提取用 Python 读 `AccountBookmarks`。

**为什么不用"旧 profile 直接连 selfsync"**：那是 birthday mismatch 场景，会清空本地数据（见上文警告）。隔离 profile + 注入是零风险路径。

### 本地 dev 踩坑（已修复，记录在代码注释）

用 `wrangler dev` 实测发现并修复了 6 个只在运行时暴露的问题（编译期全绿但会失败）：
1. `std::time::SystemTime::now()` 在 wasm 上 panic → 改 `js_sys::Date::now()`。
2. D1 → SeaORM proxy 的 meta 反序列化 `num_items: null` 崩溃 → 避开 `meta()`/`first()`，用 `raw()`。
3. D1 JSON 丢失 SQLite 类型：i32 列（`id`/`user_id`/`data_type_id`）需 `Value::Int`、i64 列（含 `num_items`/version/时间戳）需 `Value::BigInt`、bool 列（`folder`/`deleted`）需从 0/1 转 `Value::Bool` → 按列名映射。
4. BLOB 列（`specifics`/`unique_position`）在 D1 JSON 里是 base64 字符串或字节数组 → 解码回 `Value::Bytes`，否则 GET_UPDATES 返回 `specifics=none`。
5. admin 用 `nest` + `NormalizePathLayer` 导致 `/admin/` 404 → 改全路径 `merge`。
6. **真实 Chrome 发 `/command/`（带尾斜杠），但 `NormalizePathLayer` 在 wasm+axum 下未生效导致 404** → 在 fetch handler 里手动 `trim_end_matches('/')` 重建 URI。这是协议测试（发 `/command`）发现不了、只有真实浏览器才暴露的 bug。

## 已知技术债

1. COMMIT 冲突检测读全用户实体；大数据量应改为按 `id_string` 过滤。
2. CPU：Workers Free 10ms 不够（scrypt/pbkdf2 在用户初始化时执行），需 Workers Paid（默认 30s）。
3. SeaORM 固定到 git commit `84f933d`；待 crates.io 发布含 `proxy` 的版本后改回正式版。
4. ~~真实浏览器端到端验证~~ ✅ 已完成（见上）。但只测了 Chromium 登录同步；Edge 的 IMPLICIT Nigori 路径未用真实 Edge 验证。

来源（Cloudflare 官方文档，2026-12-21 核实）：[Limits](https://developers.cloudflare.com/workers/platform/limits/) · [Rust](https://developers.cloudflare.com/workers/languages/rust/) · [D1](https://developers.cloudflare.com/d1/platform/limits/) · [Containers](https://developers.cloudflare.com/containers/) · [Static Assets](https://developers.cloudflare.com/workers/static-assets/) · [Custom Domains](https://developers.cloudflare.com/workers/configuration/routing/custom-domains/) · [Environments](https://developers.cloudflare.com/workers/platform/environments/) · [Access](https://developers.cloudflare.com/workers/configuration/cloudflare-access/) · [Rollbacks](https://developers.cloudflare.com/workers/versions-and-deployments/rollbacks/)
