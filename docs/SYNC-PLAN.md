# 用户词库同步

> 「服务端 + 账号」方案，同步用户词库快照。
> 在整体架构中的位置见 [ARCHITECTURE.md](ARCHITECTURE.md) §8。

---

## 1. 同步范围

同步单元是用户词库快照 `*.userdb.txt`（每个 schema 一个文件）。

| 内容 | 是否同步 | 原因 |
|---|---|---|
| `*.userdb.txt` | 是 | 用户词频与自造词，跨端价值最高 |
| `*.custom.yaml` | 否 | 含平台特有项（候选窗位置、托盘行为、快捷键），跨端同步会互相覆盖 |
| `installation.yaml` | 否 | 含 `installation_id` 与 `sync_dir`，跨端覆盖会使设备身份错乱 |
| `dicts/`、`lua/` | 否 | 不属 librime sync 范围，由各端部署流程铺 |

rimesync 会随快照单向备份配置目录**根目录**的 YAML/TXT，因此实现上需要显式排除，
只挑 `*.userdb.txt` 上传与下载。

配置不参与同步的原因与设备差异直接相关：同一个配置项在不同端的语义不同
（`weasel.custom.yaml` 只对 Windows 有意义，`squirrel.custom.yaml` 只对 macOS 有意义），
同步后各端会拿到不属于自己的设置。

---

### 1.1 设备配置备份（每设备一份）

和词库同步分开的第二条通道，专门存**设置**，用于删掉重装后找回：

| 项 | 内容 |
|---|---|
| 备份范围 | 用户目录根下 `*.custom.yaml`（方案顺序/快捷键/标点/外观）、`custom_phrase.txt`（自定义短语）、`heng_options.yaml`（运行时选项与功能位）、`.heng/open_mode`（窗口/浏览器） |
| 不备份 | 词库与快照、缓存、`installation.yaml`（设备身份）、`.heng/sync.yaml`（凭据）、`memecub.key`（密钥） |
| 归属 | 按 `installation_id` 每设备一份，互不覆盖 |
| 自动备份 | 设置改动成功后异步上传（连续改动合并为最后一次）；登录成功时存一份基线 |
| 恢复 | 设置页「个人中心 → 配置备份」列出账号下所有设备的备份（设备名/平台/时间/大小），点「恢复」覆盖本机并重新部署 |

重装后 `installation_id` 会变，所以不会自动套用某一份：列表里按主机名/平台认出旧设备，手动挑一份恢复。恢复只写白名单文件名（`*.custom.yaml` 与 `heng_options.yaml`，挡路径穿越）；选项部分逐条重放 `option` 命令，避免输入法进程内存里的旧值把文件覆盖回去。服务端只存 JSON 文本（≤512KB），不解析。

---

## 2. 服务端不做合并

快照是文本，头部为元信息，其后每行一条词条：

```
# Rime user dictionary
#@/db_name rime_ice
#@/db_type userdb
#@/rime_version 1.13.1
#@/tick 793
#@/user_id desktop-win
你好 ni3hao3 c=5 d=2.5 t=1640000000
```

- `#@/tick` 是快照级计数器，每次 sync 递增，用于**同设备**去重。
- 词条行末的 `t=` 是最后更新的 Unix 时间戳。

**合并由各端 librime 在部署时完成**：同一「词条 + 编码」按 `t=` 取新；
同一设备的同词条只取最新 `tick`。

因此服务端为每台设备保留独立槽位，**不解析、不合并快照**。若服务端按 tick
只保留一份最新快照，其他设备的独有词条会在下次覆盖时丢失。

---

## 3. 账号与设备

| 项 | 设计 |
|---|---|
| 账号来源 | 管理页面新增，无自助注册接口；库为空时管理页可创建第一个账号（自动为 root） |
| 客户端认证 | 用户名 + 密码（argon2id，PHC 串），登录返回长期 token，无 refresh |
| 管理端认证 | **同一套账号与同一个 token**：任何账号都能进 `/admin` 管自己；`account.is_root = 1` 才能管全站，见 §5.2 |
| 设备标识 | `installation_id`，同账号内唯一 |
| `installation_id` 生成 | 由 core 接管，格式 `<platform>-<hostname>-<6 位大写十六进制>` |

口令一律 Argon2id，存储为 PHC 标准串
`$argon2id$v=19$m=19456,t=2,p=1$<salt>$<hash>`：算法与参数记录在串里，
以后调参数，历史哈希仍按串内声明验过。客户端账号与管理账号是同一张表、
同一列 `account.password_hash`；管理页也只收明文口令，哈希由服务端算。

`installation_id` 的 hostname 段截断至 24 字符（总长 ≤64），非法字符替换为
`-`；`InstallationUpdate` 只在该字段缺失时写入，故 core 先落一个可读 id 即被
librime 采用。已是 core 格式时原样保留（不反复重写）；librime 遗留的 UUID
或缺格式时生成新 id 写回 `installation.yaml`（保留文件其余键）。id 在同一
用户目录内跨重启保持稳定；目录重建（重装/迁移）会生成新 id，服务端视为新设备。

### 令牌有效期

令牌是 `token` 表里的 256 位随机串，**没有过期时间，也没有 refresh token**。
输入法全天候在后台跑，几小时或几天就失效只会让人不断重输口令，因此不做
TTL。令牌只在三种情况下失效：

| 触发 | 范围 |
|---|---|
| 该账号改口令 | 该账号全部令牌（`delete_tokens_of`） |
| 账号被删 | 同左（外键级联） |
| 设备被断开 / 解绑 | 该设备的同步令牌（`token.installation_id` = 该设备，`delete_tokens_for_device`） |

客户端登录签发的令牌会绑定 `installation_id`；后台会话令牌不绑定设备
（`installation_id IS NULL`）。输入法打开后台前先用同步令牌换一枚后台令牌
（`POST /api/account/session`），所以「断开本机」只删同步令牌，不会把当前正在
用的后台页面一起踢掉。升级前签发的旧令牌没有设备归属，断开时删不到，重新登录
一次即可换成带设备的新令牌。

### 断开与解绑

两台同账号设备的管理动作是两件事，判据都在 `device.revoked_at`：

| | 断开（`POST .../revoke`） | 解绑（`DELETE ...`） |
|---|---|---|
| 服务端动作 | 删该设备的同步令牌，写 `revoked_at` | 删槽位快照与目录、删该设备令牌，写 `revoked_at` |
| 该设备下次同步 | 401（令牌已删）；未绑定设备的旧令牌仍收到 403 `device_revoked` | 同左（墓碑还在） |
| 客户端处置 | 清本地令牌、停自动同步、状态 `revoked` | 同左 |
| 槽位与快照 | 保留 | 快照与目录删除，槽位行留墓碑 |
| 恢复绑定 | 在该设备上重新登录（带 `installation_id`） | 同左 |
| 彻底移除记录 | — | `DELETE ...?purge=1`，删行后该设备作为新设备重新注册 |

断开的语义是「让长时间不用的设备下线」：服务端删掉该设备的同步令牌，它下一次
请求就是 401（未绑定设备的旧令牌则收到 403 `device_revoked`，`code` 字段供客户端
分支，不靠文案）；客户端见 401/该码即清掉 `.heng/sync.yaml` 的令牌并停下自动
同步，`server_url` / `username` 保留供重新登录回显。设备不能靠自动同步把自己
绑回来 —— 只有 `POST /api/auth/login` 带 `installation_id` 时才清 `revoked_at`，
也就是必须有人在那台机器上重新输口令。

后台里「断开本机」因此是安全的：页面用的是换来的后台令牌（不绑定设备），删掉
的是同步令牌，当前后台会话不受影响。

解绑默认留墓碑而不删行：行一旦消失，该设备下一轮 `POST /api/devices` 会当场
重新注册，断开在几秒内就被自己撤销。「槽位与快照一起清掉、记录彻底删掉」是
两件不同的事，后者要显式带 `?purge=1`。

客户端发现被断开有两条路。定时器每轮同步会碰 `POST /api/devices`，命中即清
令牌；但一轮同步要碰 librime（导出 + 合并 + 部署），且有活动会话时整轮推迟，
最坏要等半个周期。设置页因此每秒轮询时向输入法进程投一条 `sync check`，那边
只发一次设备注册、不碰 librime，命中 401 / 403 `device_revoked` 就清令牌并把
状态写成 `revoked`。设置窗按 15 秒节流这条命令，所以管理端断开后十几秒内
「个人中心」就变成未登录。

管理页设备卡片上「断开」与「解绑」并排，已断开的设备带红色「已断开」标签与
断开时间，另给「移除记录」。

客户端侧同一条语义也留了入口：`DELETE /api/devices/{installation_id}` 删快照 +
写 `revoked_at`，不删行。

core 接管 `installation_id` 的原因：现实现在由 librime 自行生成 UUID（见
[ARCHITECTURE.md](ARCHITECTURE.md) §10 第 6 条），既不可读也无法保证跨设备唯一，
而服务端以它作为槽位键。改为可读格式后，管理页面的设备列表与本地同步目录
都能直接看出是哪台机器。

---

## 4. 数据模型

```sql
CREATE TABLE account (
  id            INTEGER PRIMARY KEY,
  username      TEXT    NOT NULL UNIQUE,
  password_hash TEXT    NOT NULL,
  created_at    INTEGER NOT NULL,
  is_root       INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE device (
  id              INTEGER PRIMARY KEY,
  account_id      INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  installation_id TEXT    NOT NULL,
  display_name    TEXT    NOT NULL,
  platform        TEXT    NOT NULL,
  last_seen_at    INTEGER,
  last_sync_at    INTEGER,
  revoked_at      INTEGER,
  UNIQUE (account_id, installation_id)
);

CREATE TABLE snapshot (
  id              INTEGER PRIMARY KEY,
  account_id      INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  installation_id TEXT    NOT NULL,
  file_name       TEXT    NOT NULL,
  size            INTEGER NOT NULL,
  sha256          TEXT    NOT NULL,
  tick            INTEGER,
  updated_at      INTEGER NOT NULL,
  UNIQUE (account_id, installation_id, file_name)
);
```

快照本体落磁盘（`data/<account_id>/<installation_id>/<file_name>`），
表中只存元数据。`sha256` 用于客户端判断是否需要传输，`tick` 用于管理页面显示。

`account` 表服务**客户端登录**与**管理后台**：每个账号都能同步词库、也能用同一个
token 进 `/admin` 管理自己的设备与口令；`is_root = 1` 的账号额外管理系统里的其
他账号与全站设备。库为空时创建的第一个账号自动为 root。

不存同步历史流水，管理页面只展示各设备的最后一次同步状态。

---

## 5. 接口

### 5.1 客户端

| 方法 | 路径 | 说明 |
|---|---|---|
| POST | `/api/auth/login` | 登录，返回 token；可选带 `installation_id`，带上即「重新绑定」断开过的设备 |
| GET | `/api/devices` | 本账号设备列表 |
| POST | `/api/devices` | 注册或更新本机设备（被断开的设备返回 403 `device_revoked`） |
| DELETE | `/api/devices/{installation_id}` | 解绑本机（删快照 + 留墓碑，与后台「断开」同语义；要重新登录才能绑回来） |
| GET | `/api/sync/manifest` | 全部设备的文件清单（名称 + sha256 + tick） |
| GET | `/api/sync/file/{installation_id}/{name}` | 下载单个快照 |
| PUT | `/api/sync/file/{installation_id}/{name}` | 上传，整份覆盖本机槽位 |

鉴权统一为请求头 `Authorization: Bearer <token>`。
不存在 `/api/auth/register`，账号只能由管理页面创建。

客户端登录与管理端登录共用同一套按源 IP 的退避：5 次失败锁 30s、逐次倍增
封顶 900s，锁定期内不做 Argon2 校验（客户端账号口令允许 4 位，没有这层就是
可爆破入口）。退避表在服务实例里（`AppState`），不是进程级静态。

上传与下载只接受文件名匹配 `*.userdb.txt` 的请求。

`POST /api/devices` 请求体：

```json
{ "installation_id": "desktop-win-D4F1A2", "display_name": "台式机", "platform": "windows" }
```

`GET /api/sync/manifest` 响应体：

```json
{
  "devices": [
    {
      "installation_id": "macbook-pro-9B3C11",
      "display_name": "MacBook Pro",
      "platform": "macos",
      "last_sync_at": 1760450400,
      "files": [
        { "name": "rime_ice.userdb.txt", "size": 98304, "sha256": "…", "tick": 812 }
      ]
    }
  ]
}
```

### 5.2 管理页面

账号面（任何已登录账号，管自己）：

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/account/me` | 当前账号与角色（`username` / `is_root`） |
| POST | `/api/account/login` | 账号登录（任何账号），返回 token 与角色 |
| POST | `/api/account/password` | 修改自己的密码（须验旧口令，旧会话全部失效） |
| POST | `/api/account/session` | 用当前令牌换一枚不绑定设备的后台会话令牌（设置页打开后台前先换） |
| GET | `/api/account/profiles` | 本账号所有设备的配置备份清单（设备名/平台/时间/大小） |
| GET / PUT / DELETE | `/api/account/profiles/{installation_id}` | 取 / 整份覆盖 / 删掉一份配置备份（JSON 文本，≤512KB） |
| GET | `/api/devices` | 自己的设备列表（含快照用量） |
| POST | `/api/devices/{installation_id}/revoke` | 踢自己的设备下线（保留槽位与数据） |
| DELETE | `/api/devices/{installation_id}` | 解绑自己的设备（删数据与设备令牌，留墓碑；`?purge=1` 连记录一起删） |

系统面（仅 root）：

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/admin/init-status` | 库里有没有账号（公开） |
| POST | `/api/admin/init` | 创建第一个账号（自动为 root）：用户名 + 明文口令（公开、仅一次） |
| GET / POST | `/api/admin/users` | 用户列表 / 新增用户 |
| POST | `/api/admin/users/{name}/passwd` | 重置某个用户的口令（root 自己的口令走 `/api/account/password`） |
| DELETE | `/api/admin/users/{name}` | 删除用户（级联其设备与快照；root 不能删） |
| GET | `/api/admin/devices` | 全部设备，按账号分组 |
| POST | `/api/admin/devices/{installation_id}/revoke` | 断开任意设备（踢下线，保留槽位） |
| DELETE | `/api/admin/devices/{installation_id}` | 强制解绑（删槽位与快照，留墓碑） |
| DELETE | `/api/admin/devices/{installation_id}?purge=1` | 连槽位行一起删（该设备下轮同步当新设备重新注册） |
| GET | `/api/admin/stats` | 全站设备/活跃/占用聚合 |

鉴权分三层：账号面（`/api/account/*`、自己的 `/api/devices/*`）任何有效令牌都能
过；系统面（`/api/admin/*`）在有效令牌之上还要求 `is_root = 1`，否则 403
（`code: not_root`）；库里没有任何账号时系统面返回 409（`not_initialized`），
令牌缺失或无效返回 401。公开端点只有 init-status / init / account/login。

口令模式：管理页只收明文口令，服务端自己算 Argon2id 哈希后写
`account.password_hash`；没有独立的凭据文件，也没有会话签名密钥——令牌就是
`token` 表里的随机串，与客户端用的是同一套。改密会删掉该账号的全部令牌。
登录按源 IP 退避：5 次失败锁 30s、逐次倍增封顶 900s，锁定期内不做口令校验。
口令无法找回：root 是第一个账号加 `is_root` 标记，重置要重建库。

未初始化时 `/admin` 显示「创建 root 账号」卡片（用户名 + 口令 + 确认），
已初始化未登录显示登录卡片。普通账号登录后只有「我的设备 / 改密码」两个标签；
root 额外有「用户 / 同步记录」与顶栏全站统计。root 账号不能用「改密码／删除」
两个用户入口动它（前者要求验旧口令，后者会让后台永久无人可进）。

`/admin#t=<token>` 可直接免口令进主界面：设置页「个人中心 → 管理后台」先用
同步令牌换一枚后台令牌（`POST /api/account/session`），再把它拼进这个 fragment
用系统浏览器打开，页面读到后立即落 `localStorage` 并从地址栏抹掉。

---

## 6. 客户端同步流程

一轮同步按以下顺序执行（`core/src/sync.rs` 的 `run_sync`）：

0. **会话门闩** —— 先查活动会话计数，为 0 再持 `SESSION_GATE` 并复核；
   存在活动会话则整轮推迟（见下节）。`heng_start_session` 全程持同一把锁，
   会话创建最多等待一轮同步（秒级）。
1. **注册设备** —— `POST /api/devices` 登记本机 installation_id、主机名、平台。
2. **拉取** —— 取 manifest，比对 sha256，把其他设备槽位中有变化的
   `*.userdb.txt` 下载到本地 `sync/<other_id>/`。拉取必须先于导出：
   librime 的合并只处理合并前已存在于 `sync/` 下的文件。
3. **导出与合并** —— 调 `heng_sync_user_data()` 并 join 维护线程
   （`sync_user_data_blocking`）。librime 内部依次执行
   `CleanupAllSessions` → 导出本机快照到 `sync/<installation_id>/` →
   合并 `sync/` 下全部槽位 → deploy 重建索引。合并由 librime 完成，
   core 不自行读写 userdb。
4. **上传** —— 把导出后的本机快照逐个 PUT，整份覆盖本机槽位。
5. **收尾** —— 删除待合并标记，状态置 `ok`。

网络 IO 全部走同步模块自带的 timer 线程，调用方（设置页、CLI）只发起
唤醒，不被阻塞。

### 待合并标记

合并依赖 deploy 重建索引，且 librime sync 会先销毁全部会话。拉取到变更
但存在活动会话时，整轮同步推迟，并写下标记
`<user_dir>/.heng/pending-merge`：

- 无活动会话时正常执行，完成后删除标记
- 有活动会话时写标记退出；标记由引擎启动（`sync::init`）与会话计数归零
  （`heng_end_session` 末尾调 `notify_sessions_idle`）两条路径检查后补跑

manifest 的 sha256 与本地一致时不写标记、不传输。

---

## 7. 触发机制

| 路径 | 机制 |
|---|---|
| 定时器 | 进程内低频线程，默认间隔 30 分钟；账号配置完成（登录或开开关）时拉起，未配置/已停用不起线程 |
| 立即同步 | 设置页「立即同步」与 `heng-cli sync now`：唤醒定时器马上跑一轮，不等间隔 |
| 补跑 | 待合并标记存在时，引擎启动与会话计数归零两条路径各检查一次 |
| 上屏字数触发 | `Engine::get_commit` 钩子累计上屏字符数，≥200 字（`COMMIT_TRIGGER_CHARS`）且距上次网络往返 ≥120 秒（`MIN_TRIGGER_INTERVAL_SECS`）→ 唤醒一轮；间隔闸未过时计数保留，闸一过下次上屏即触发；成功一轮后清零 |
| 会话结束 flush | 会话计数归零时若有未上云字数（或待合并标记）→ 立即补跑：保证"放下设备"前数据一定上服务端 |
| 会话启动轻拉取 | `Engine::create_session` 钩子，距上次网络往返 ≥300 秒（`SESSION_PULL_INTERVAL_SECS`）→ 后台**轻拉取**（注册 + manifest + 下载他人槽位，不碰 librime、不需会话门闩）；拉到新数据写待合并标记，合并仍走门闩路径（无会话立即补跑，有会话等结束） |
| 重试 | 被跳过（上一轮未结束）与被推迟（活动会话）60 秒后再试；失败按指数退避，封顶 6 小时 |

设计意图：端到端延迟 = 上传延迟 + 拉取延迟，两侧各有专属触发点——
上传侧字数阈值 + 结束 flush 覆盖"放下设备"时刻，拉取侧会话启动轻拉取
覆盖"换到这台设备开始打字"时刻；30 分钟定时器只作兜底。轻拉取刻意
不含 librime 步骤：合并必须 `CleanupAllSessions`，而数据落盘不需要，
拆开后打字进行中也能拉取。热路径（`get_commit`）只有一次原子加，
未配置/停用时过阈值即清账，零锁开销。

定时器与同步执行都在同步模块自己的线程上：网络 IO 与 librime deploy 不占
调用方线程，设置页与 CLI 只做唤醒。六端同一套机制，无平台分支。

四条开销约束：

- 未到间隔时不发起任何请求，只比较时间戳（触发判定为纯内存原子操作）
- 传输前先比对 manifest 的 sha256，无变化不上传也不下载
- 失败静默处理，按指数退避重试，不弹窗、不阻塞输入
- 触发阈值/间隔为编译期常量，不进配置文件（避免误配出请求风暴）

---

## 8. 管理页面

单文件 HTML，内嵌进服务端二进制（`include_str!`），由 axum 直接返回，
不引入构建链与外部依赖。

标签按角色显示。普通账号只有「我的设备 / 改密码」；root 额外有用户与同步记录：

| 标签 | 谁可见 | 内容 |
|---|---|---|
| 我的设备 / 设备 | 所有账号 | 已绑定设备数、快照总大小、最近同步；root 看全站，普通账号只看自己 |
| 用户 | root | 用户列表、新增用户、重置口令、删除 |
| 同步记录 | root | 各设备的最后一次同步状态，不存历史流水 |
| 改密码 | 所有账号 | 改自己的口令（验旧口令，改完该账号全部令牌失效） |

普通账号的设备操作走 `/api/devices/*`（作用域限定本账号）；root 走
`/api/admin/devices/*`（可作用于任意账号）。

初始化流程：库里没有任何账号 → 管理页显示「创建 root 账号」卡片 → 填用户名
与口令（至少 8 位）→ `POST /api/admin/init` 建出第一个账号并自动标记
`is_root` → 页面随即用同样的口令登录。入口只开一次：库里有账号后该端点
一律 409。忘记口令没有后门，只能重建库。

设置页「个人中心」有「管理后台」一行：未登录时提示先登录，已登录则先用同步
令牌向 `POST /api/account/session` 换一枚后台令牌，再拼成 `<server>/admin#t=<token>`
用系统浏览器打开（换不到就退回同步令牌，旧服务端仍可用）。

---

## 9. 部署

Rust + axum + SQLite，单二进制，与 core、ClipSync 服务端技术栈一致。
部署在自有服务器，建议启用 HTTPS。

二进制为 Windows 无控制台子系统（`#![windows_subsystem]`）：被计划任务或
资源管理器拉起时不弹控制台窗口。从终端启动时继承父进程控制台，启动日志
走那个终端；窗口化拉起时没有 stdout。

---

## 10. 实现状态

| 项 | 状态 | 落点 |
|---|---|---|
| core：同步模块 | 完成 | `core/src/sync.rs`：timer 线程、会话门闩、指数退避；拉取先行、librime 导出合并、上传收尾（§6） |
| core：`installation_id` 接管 | 完成 | `ensure_installation_id`（§3），引擎初始化时执行 |
| core：统一同步目录 | 完成 | `sync_root()` = `<user_dir>/sync`，六端同一相对路径，librime sync 目录即此 |
| ABI v11 | 完成 | `heng_sync_configure` / `heng_sync_set_enabled` / `heng_sync_now` / `heng_sync_config` / `heng_sync_status` / `heng_installation_id`；`heng.h` 与 `patches/windows/heng.def` 同步 |
| CLI | 完成 | `heng-cli sync status\|login\|now\|on\|off`；密码经第三参数或 stdin |
| 设置页「同步」 | 完成 | 设置窗第 7 页（页号 0-8）：状态卡、开关、立即同步、退出登录；账号录入走 CLI（设置窗无键盘输入通路），状态由主循环 500ms 轮询刷新 |
| 服务端 | 完成 | `server/`：axum + rusqlite(bundled) + argon2id(PHC)，lib/bin 双目标；单套账号（`account.is_root` 分角色），任何账号都能进后台管自己，root 管全站，无独立凭据文件 |
| 测试 | 完成 | core sync 11 项 + ui 7 项单测；服务端 13 项单测 + 9 项集成测试；冒烟覆盖 id 接管、登录落盘、上传、第二设备收发、词条级跨设备合并 |
| 管理页重设计 | 完成 | 设计 token 化、暗色跟随系统、4 套内联 SVG 空态、自定义 modal/toast、表格分页（默认 50/页）、窄屏表格转卡片；顶栏状态聚合 `GET /api/admin/stats`（单 SQL 聚合 4 个数，零写入零迁移）。单文件 HTML，`include_str!` 进二进制，约束（无构建链、无外部 CDN、所有现有 DOM id/字面量）保留 |
| 事件触发同步 | 完成 | `core/src/sync.rs`：上屏字数触发（≥200 字 + 120s 间隔闸，`Engine::get_commit` 唯一汇合点钩子）、会话结束 flush、会话启动轻拉取（≥300s，不碰 librime 绕开门闩）；30 分钟定时器降级为兜底。钩子挂 `Engine::get_commit`/`create_session`，六端自动生效。真机 E2E：fcitx5 dev 壳 XTest 打 210 字 → 会话结束 flush 上传真实词库（6.2KB）至服务端，171 秒内完成 |

`heng_sync_user_data` 已存在（见 [ARCHITECTURE.md](ARCHITECTURE.md) §8），
作为本方案的导出环节保留；新增导出统一走 `sync_user_data_blocking`
（sync + join 维护线程），返回时快照已落盘。

`installation_id` 接管、统一同步目录、同步编排三项落在 core，六端外壳不
各自实现；桌面三端经 `heng.h` 的 ABI v11 调用，移动三端经同一 C ABI 接入。
