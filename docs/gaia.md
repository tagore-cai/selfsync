# Gaia 身份服务

`selfsync-server` 内置了完整的 Gaia 兼容身份服务，让 Chromium 无需 Google 账号即可登录并同步。它负责 Dice 登录页、OAuth2 授权码/令牌签发与校验，以及与 `/command` 的身份衔接。

## 1. Chromium 的 URL 拆分

Chromium（见 `google_apis/gaia/gaia_urls.cc`）把认证端点分布在几个独立的命令行开关下：

| 开关 | 默认 origin | 本服务提供的端点 |
|---|---|---|
| `--gaia-url` | `https://accounts.google.com` | `/signin/chrome/sync`、`/ListAccounts`、`/ServiceLogin`、`/Logout`、`/chrome/blank.html`、`/GetCheckConnectionInfo` |
| `--google-apis-url` | `https://www.googleapis.com` | `/oauth2/v4/token`、`/oauth2/v2/tokeninfo`、`/oauth2/v1/userinfo`、`/GetUserInfo` |
| `--lso-url` | `https://accounts.google.com` | `/o/oauth2/auth`、`/o/oauth2/token`、`/o/oauth2/revoke` |
| `--sync-url` | `https://clients4.google.com/chrome-sync` | `/command/`（数据面） |

环境变量 / CLI 参数可让**四个开关指向同一个地址**：

```bash
SESSION_SECRET=$(openssl rand -hex 32) \
  selfsync-server --addr=127.0.0.1:8080
```

启动 Chromium：

```bash
chromium --user-data-dir=$HOME/.selfsync-chromium \
  --sync-url=http://127.0.0.1:8080 \
  --gaia-url=http://127.0.0.1:8080 \
  --lso-url=http://127.0.0.1:8080 \
  --google-apis-url=http://127.0.0.1:8080 \
  --oauth2-client-id=1234 --oauth2-client-secret=2345
```

若要把身份面与数据面拆成两个 host（例如 `auth.example.com` / `sync.example.com`），额外设置 `--gaia-addr` / `SELFSYNC_GAIA_ADDR`：

```bash
selfsync-server --gaia-addr=127.0.0.1:8082   # 独立 Gaia 监听；默认仍挂在同步端口
```

两个 host 下功能不受影响：Chromium 的 `http_bridge.cc` 对 `/command` 设置 `credentials_mode = Omit`，**同步请求本身不带任何 cookie**，身份靠 `Authorization: Bearer <access_token>` 和 protobuf `share` 字段传递。

## 2. 身份链路

```
1. Chromium 打开 --gaia-url/signin/chrome/sync?ssp=1
   → 无 selfsync_gaia 会话 cookie 时返回登录页
   → 提交 /signin/submit，校验 accounts 表，签发 HMAC 会话 cookie

2. 已登录时返回 Dice 响应头
   X-Chrome-ID-Consistency-Response:
     action=SIGNIN,authuser=1,id=<gaia_id>,email=<email>,authorization_code=<一次性 code>
   并 302 到 /enable_sync（返回 action=ENABLE_SYNC）

3. Chromium 用 code 请求 --google-apis-url/oauth2/v4/token
   → 数据库校验一次性、5 分钟有效的 code，签发 access_token + refresh_token
   → /oauth2/v2/tokeninfo、/oauth2/v1/userinfo、/GetUserInfo 按 token 解析真实账号
   → refresh_token 轮换，/o/oauth2/revoke 可撤销

4. 同步请求 POST --sync-url/command/ 携带 Authorization: Bearer <access_token>
   与 ClientToServerMessage.share = <email>
```

`accounts` 与 `admins` 是两套互不混用的身份：管理员不能登录同步，Gaia 账户不能进管理后台。密码用 PBKDF2-HMAC-SHA512 + 随机盐（100,000 次迭代）哈希，会话是 HMAC-SHA256 签名的无状态 cookie，以 kind (`admin` / `gaia`) 隔离；哈希与 cookie 格式与 `crates/sync-worker` 完全一致，D1 导出的账户表可直接导入 SQLite。

`gaia_id` 由邮箱经 SHA-256 派生为稳定的 18 位数字，不依赖创建时间。

## 3. 账户管理

管理页位于 `SELFSYNC_ADMIN_ADDR`（默认 `127.0.0.1:8081`），需要邮箱密码登录：

1. 首次打开 `http://127.0.0.1:8081/admin/login`，创建第一个管理员。
2. 进入 `/accounts` 添加 Gaia 同步账户（邮箱 + 密码）；同邮箱重新提交可改密码，密码留空则保留原密码。
3. 用该邮箱密码在 Chromium 登录页完成登录；不同邮箱的同步数据完全隔离。
4. 管理页首页的「账号」区块可对每个 `(email, browser)` 配置执行「清空数据」或「删除」：清空会删除同步实体、轮换加密密钥与 `store_birthday` 并重新初始化 Nigori/永久书签目录；删除会移除该 profile 的同步实体、用户行与设备记录，下次同步时重新创建。
5. 在 `/accounts` 删除 Gaia 账户会级联删除该邮箱的 OAuth token/code、所有同步 profile、同步实体与设备记录。

Chromium 设置页的「重置同步」走 `/command` 的 `CLEAR_SERVER_DATA`；关闭同步的 `SyncDisabledEvent` 由 `/event` 接收并记录日志。

管理页仍保留 loopback Host 校验与同源 POST 校验（跨站 POST 返回 403），登录态 cookie 为 `selfsync_admin`（`Path=/`）。

## 4. `/command` 的 Bearer 校验策略

Chromium 在同步请求中带 `Authorization: Bearer <access_token>`，但旧部署（只用 `--sync-url`、仍登录 Google 账号）带的是 Google 的 token，本服务无法校验。为避免破坏现有部署，默认采用**混合模式**：

| 请求带 Bearer | 处理结果 |
|---|---|
| 命中本地 `oauth_tokens` 且未过期 | 以 token 绑定的邮箱为权威身份；若 `share` 与之冲突则返回 401 |
| 未命中（含 Google/Edge MSA token、无 token） | 回退到 `share`（旧行为） |

设置 `--gaia-require-token` 或 `SELFSYNC_GAIA_REQUIRE_TOKEN=1` 可开启**严格模式**：没有本地有效 token 的同步请求一律返回 HTTP 401。Chromium 收到 401 会清除缓存 token 并通过 Gaia 重新获取，因此完整 Gaia 部署建议开启。注意严格模式不兼容 Edge MSA 或未通过本服务 Gaia 登录的 Chrome。

## 5. 端点一览

| 方法 | 路径 | 说明 |
|---|---|---|
| GET/POST | `/ListAccounts` | LSO 账户列表探测，返回 `["gaia.l.a.r", [""]]` |
| GET | `/signin/chrome/sync` | Dice SIGNIN，签发一次性授权码或返回登录页 |
| POST | `/signin/submit` | 校验 Gaia 账户密码，设置 `selfsync_gaia` cookie |
| GET | `/enable_sync` | Dice ENABLE_SYNC |
| GET | `/ServiceLogin`、`/Logout`、`/blank.html`、`/chrome/blank.html`、`/GetCheckConnectionInfo` | 登录/登出/跳转辅助端点 |
| GET | `/o/oauth2/auth`、`/oauth2/v4/auth` | OAuth2 授权端点；未登录时先登录再回跳，签发一次性 code |
| POST | `/oauth2/v4/token`、`/o/oauth2/token` | `authorization_code` 与 `refresh_token` 令牌交换 |
| GET/POST | `/oauth2/v2/tokeninfo` | 校验 access_token，返回 `user_id`(gaia_id)、`email`、`scope`、`expires_in` |
| GET/POST | `/oauth2/v1/userinfo` | 返回 `id`、`email`、`verified_email` |
| GET/POST | `/GetUserInfo` | 按 token 或 Gaia 会话返回 `email`、`gaia_id`、`is_saml` |
| POST | `/o/oauth2/revoke` | 撤销 access/refresh token |

Token 来源同时支持 `Authorization: Bearer`、查询参数 `access_token` 与表单 body `access_token`。OAuth `redirect_uri` 仅允许本站同源、相对路径（`//` 开头除外）或本机回环地址，避免开放重定向。

## 6. 安全注意事项

- **务必设置 `SESSION_SECRET`**：未设置时会使用开发常量并在启动时告警，任何人都能伪造管理员/Gaia cookie。
- 同步端口 `/command` 与 Gaia 登录端点默认无 Cloudflare Access 之类交互式认证（浏览器 sync engine 无法完成 302 登录跳转）；请放在受控网络或带认证的反向代理之后。
- 管理端口默认只绑 loopback；非 loopback 绑定时启动会告警，请加认证代理。
- 令牌与授权码存于 SQLite `oauth_codes` / `oauth_tokens` 表；授权码 5 分钟有效且一次性，access token 1 小时有效，refresh token 30 天未使用过期并在轮换时作废旧对。

## 7. 与 Cloudflare Worker 版本的关系

`crates/sync-worker` 的 `fake_gaia.rs` 仍使用写死的固定邮箱/令牌 stub；原生 server 的 `src/gaia/` 是完整实现。两者的 `admins` / `accounts` 表结构与密码哈希、会话签名格式兼容，可以共享账户数据，但 OAuth 令牌表只由原生 server 使用。
