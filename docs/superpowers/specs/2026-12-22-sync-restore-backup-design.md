# DroidLink 单向自动同步、增量历史与恢复设计

- 日期：2026-12-22
- 状态：待评审（v2：补充 Syncthing 式调度、断线恢复、恢复预览与 Android 适配风险）
- 范围：联系人、短信（SMS 文本）、通话记录三类数据的同步、备份快照、恢复到电脑/手机
- 依赖现有模块：`sync`、`db`、`version`、`commands`、Android Companion、`Messages/CallLogs/Contacts/VersionHistory/Settings` 页面

## 1. 目标与非目标

### 1.1 目标

1. **单向同步**：数据只从手机流向电脑。同步引擎不包含任何写设备路径。
2. **事件驱动自动同步（参考 Syncthing）**：联系人/短信/通话记录任一发生变化即触发对应类型的同步；变化触发带聚合等待、最小间隔冷却、批量变更沉降与单飞尾随合并，避免短时间反复触发或被其他软件的批量修改/恢复带乱；周期扫描仅作为漏检补充。
3. **全量版本历史**：每一次有效变化都生成一个可恢复的版本，默认永久保留全部版本。
4. **恢复到手机**：支持版本历史中的单条记录恢复，以及整批快照恢复；恢复前必须预览并支持详细对比，按自然键去重、增量补齐。
5. **短信合规写入**：由于 Android 限制，短信恢复到手机必须临时将 Companion 设为默认短信应用，用户确认后执行，完成后自动交还。
6. **健壮性**：USB 断联/重连、Companion 被杀、角色交还失败等场景均可恢复；任何中断不产生半成品数据或丢失游标。
7. **安全模型不变**：零网络、纯 USB ADB、Android 端被动、零 `adb forward/reverse`；恢复接收器只接受持有 `android.permission.DUMP` 的调用方（ADB shell）。

### 1.2 非目标

- 不同步、不恢复 MMS/RCS/5G 消息及其附件。
- 不把电脑端的修改自动推送回手机；唯一的写手机路径是用户显式发起的恢复任务。
- 不引入网络传输、云同步或后台常驻的 Android 主动连接。
- 不改造文件夹同步模块（其 FastCDC/xxHash 机制保持不变）。

## 2. 现状事实（设计依据）

- `SyncEngine` 已有自动同步线程：每 5 秒通过广播 `EXPORT_CHANGES` 查询三个 provider，每 300 秒做一次全量；`auto_sync` 设置默认 `"false"`，连接时仅当开启才启动。
- 同步写入是 upsert + 删除后的自然键集合差，带删除阈值保护（超过 1/4 且大于 5 条时拒绝）。
- `restore_version` 目前只把版本重新写回本地 SQLite（`commands/mod.rs`），不写手机。
- `versions` 表按条目记录 desktop 删除/恢复历史；同步本身不生成版本记录。
- Companion 已有 `READ_CONTACTS/WRITE_CONTACTS/READ_SMS/READ_CALL_LOG/READ_PHONE_STATE`，无 `WRITE_CALL_LOG`，无写入短信能力；`ContentObserverManager` 已在 `DroidLinkService` 注册三个观察器，但计数只在内存中，桌面无法感知。
- Companion 使用 `adb shell am broadcast` + `/data/local/tmp/.droidlink_*` 临时文件 + `adb pull` 的纯 ADB 文件通道。

## 3. 架构与不变量

### 3.1 三个部件

1. **同步引擎（只读手机）**：读取手机数据、写入本地 SQLite，并把本次变化整理为 changeset。
2. **备份引擎（本地 `backup` 模块）**：changeset 落盘、检查点、快照版本、`record_history`、校验与 GC。
3. **恢复引擎（本地 `restore` 模块 + Companion 恢复端）**：唯一允许写手机的代码路径。打包 payload → 推文件 → 广播 → 等待结果 → 对账。

### 3.2 核心不变量

- 同步线程不调用任何写设备 ADB/广播；恢复由 `restore` 模块独立发起。
- 每次同步以“changeset 文件先落盘，再单事务提交 DB + changeset 元数据 + 快照/历史 + `synced_seq`”完成；启动/重连时对账，任何中断都不产生半成品 changeset 或推进游标。
- 每个 changeset 生成一个版本（快照指针），默认不删除任何版本。
- 触发调度满足：有聚合等待、最大等待上限、冷却、批量沉降、单飞与尾随合并；周期扫描只补漏，不作为主触发。
- 恢复不是同步的一部分；恢复后通过 `restore_ledger` 与自然键对账，避免下一次同步重复插入。
- 恢复前必须预览并可查看字段级对比；用户确认后才进入权限/角色流程与写入。
- 恢复到手机期间暂停该设备的事件驱动同步；对账完成后再恢复 watcher。
- 同一设备同一时刻只执行一个同步/扫描/恢复写任务；新事件合并为尾随一次。
- Android 端不申请 INTERNET；所有新增组件沿用 DUMP 权限保护与路径白名单。

## 4. 事件驱动单向同步

### 4.1 手机侧事件源

- 扩展现有 `ContentObserverManager`：三类观察器变化后累计事件，在去抖窗口（约 800ms 安静，最长 1 秒）结束后**原子写入**（临时文件 + rename）`/data/local/tmp/.droidlink_change_seq.json`，内容：

```json
{"seq": 42, "types": ["sms", "call_logs"], "origin": "provider", "events": 7}
```

- `seq` 单调递增，持久化到 `SharedPreferences`，服务重启后继续（应用数据被清则从 0 重新开始，桌面据此判定回退）；`types` 记录本窗口内变化类型；`origin` 为 `provider` 或 `restore`；`events` 为本窗口内观察器回调次数，用于批量变更检测。
- 观察器自身不执行任何同步或查询，只写小文件。
- 恢复端写入成功后主动 bump `seq` 并标记 `origin: "restore"`。

### 4.2 桌面侧事件消费与调度（参考 Syncthing）

每个已连接设备启动一个常驻 watcher 进程：`adb shell` 执行长驻循环，持续读取 `change_seq.json`，`seq` 改变时输出一行（并定期输出心跳）；断线时重连，失败时退化为 1 秒一次读取；watchdog 在长时间无输出时判定 watcher 异常并重连/降级。触发完全由 `seq` 驱动，不再用 `EXPORT_CHANGES` 轮询判断是否有变化；`EXPORT_CHANGES` 仅保留给手动“全量校验”和补漏扫描。

调度规则（对应 Syncthing 的 `fsWatcherDelayS` / `fsWatcherTimeoutS` / `rescanIntervalS` 思路）：

1. **聚合等待（quiet period）**：收到新的 `seq` 后不立即同步，先等待 `change_quiet_ms`（默认 3000ms）内没有新事件；期间每来一次新事件重置等待，但总等待不超过 `change_max_delay_ms`（默认 30000ms），避免持续变化导致永不触发。
2. **批量变更沉降（bulk settling）**：若 10 秒内 `seq` 增长超过 `burst_seq_threshold`（默认 20）或手机上报的 `events` 超过 `burst_event_threshold`（默认 100），判定为批量修改（例如其他备份/恢复软件批量写入或清空）。此时进入批量沉降：等到安静 `bulk_quiet_ms`（默认 60 秒）或达到 `bulk_max_delay_ms`（默认 5 分钟）后只同步一次，避免把半途状态写入历史；同步完成后进入 `bulk_cooldown_ms`（默认 60 秒）冷却，并追加一次补漏扫描确认最终状态。UI 提示“检测到批量变更，已合并为一次同步”。
3. **最小间隔（cooldown）**：两次由变化触发的同步启动之间至少间隔 `min_sync_interval_ms`（默认 10000ms）。冷却期间的新事件只置 `pending` 标志，冷却结束后合并为一次尾随同步。
4. **单飞与尾随**：同一设备同一时刻只允许一次同步/扫描（包括周期扫描与手动扫描）；运行中的新事件只置 `pending`，当前同步结束后若 `pending` 为真，再执行一次合并同步，不并发、不丢尾。
5. **删除保护**：删除阈值保护保留；大批删除/清除会因批量沉降合并为一次同步，仍超过阈值则拒绝应用并提示，不写入本地库。
6. **origin=restore**：不重复拉取，先走恢复对账流程。
7. **同步期间的新事件**：合并到尾部一次同步，不中断当前事务。

**周期扫描（补漏，不是主触发）**：保留后台定时全量扫描作为 watcher 的补充，捕获观察器漏掉的变化（服务被杀、OEM 限制、应用数据被清、未触发 observer 的 provider 写）。

- `rescan_interval_s` 默认 3600 秒（与 Syncthing 默认一致），实际间隔在 3/4～5/4 之间随机，避免多设备同时扫描；可配置，`0` 关闭。
- 每次连接/重连/应用启动时总是先做一次 catch-up 扫描（Syncthing 启动即扫描）；若 `seq` 回退、文件缺失或 Companion 重装，则升级为全量校验。
- 用户手动“全量校验”立即执行一次，不重置周期计时。
- 周期扫描与事件同步共用单飞队列，运行中到期则合并。

调度参数默认值集中在设置（高级同步设置）中可调，修改后重启 watcher 生效。旧的每 5 秒广播轮询与每 300 秒定时全量逻辑移除。

### 4.3 一次变化到版本的流程

```
provider 变化
  -> ContentObserver（累计，800ms 安静 / 1s 最长）
  -> change_seq.json（原子写入：seq++, types, origin, events）
  -> 桌面 watcher 感知
  -> 聚合等待（quiet 3s / max 30s；批量沉降 60s / max 5min）
  -> 冷却与单飞检查（新事件合并为 pending）
  -> 同步受影响类型（读取手机、收集 ChangeOp）
  -> changeset 临时文件 + fsync + 原子 rename（含 chain_hash、sha256）
  -> SQLite 单事务：应用 upsert、插入 changeset/快照/record_history 元数据、推进 synced_seq
  -> 按需触发滚动检查点策略（见 5.5）
```

## 5. 增量快照与全量历史

### 5.1 存储布局

```
<data>/backups/<serial>/
  cp-000012.json.zst        # 全量检查点（基线）
  cs-000000123.jsonl.zst    # 行级变更集（一个同步/恢复周期一个）
```

压缩使用 `zstd`；若压缩后不小于原文，回退为 raw，并在文件头用 1 字节标记（0x00 raw / 0x01 zstd）。

### 5.2 变更集格式（JSONL）

```json
{"t":"sms","k":"<natural_key>","op":"add","h":"<blake3-256>","r":{...完整记录...}}
{"t":"contacts","k":"<natural_key>","op":"upd","h":"<blake3-256>","r":{...完整记录...}}
{"t":"call_logs","k":"<natural_key>","op":"del","h":"<旧hash>"}
```

- `t`：`contacts` | `messages` | `call_logs`。
- `k`：自然键（见 5.3）。
- `h`：记录确定性序列化后的 BLAKE3-256（键排序、UTF-8、无多余空白）。
- `op`：`add` / `upd` / `del`；`del` 只带旧哈希，不带记录体。
- 一次同步周期产出一个 changeset，只包含本次变化，成本 O(变化量)。

### 5.3 自然键定义

- 联系人：归一化电话号码去重排序后以 `,` 连接；无电话号码时退化为 `name:<trim(display_name)>`。归一化：只保留数字与 `+`。
- 短信：`<normalized_address>|<date>|<date_sent>|<type>|<sha256_hex(body)>`。
- 通话记录：`<normalized_number>|<date>|<duration>|<type>`。
- 原 Android `_id` 仅作为设备侧引用，不进入自然键。

三张本地表新增列与索引，并在迁移时回填：

```sql
ALTER TABLE contacts   ADD COLUMN natural_key TEXT DEFAULT '';
ALTER TABLE messages   ADD COLUMN natural_key TEXT DEFAULT '';
ALTER TABLE call_logs  ADD COLUMN natural_key TEXT DEFAULT '';
CREATE INDEX IF NOT EXISTS idx_contacts_natural_key  ON contacts(device_serial, natural_key);
CREATE INDEX IF NOT EXISTS idx_messages_natural_key  ON messages(device_serial, natural_key);
CREATE INDEX IF NOT EXISTS idx_call_logs_natural_key ON call_logs(device_serial, natural_key);
```

同步 upsert 前先按 `(device_serial, natural_key)` 查重：若命中且设备 `_id` 不同（恢复后系统分配了新 id），迁移该行到新 id 并更新哈希；否则正常 upsert。这样恢复后的下一次同步不会产生重复行。

### 5.4 元数据表

```sql
CREATE TABLE IF NOT EXISTS backup_checkpoints (
  id TEXT PRIMARY KEY,
  device_serial TEXT NOT NULL,
  seq INTEGER NOT NULL,
  path TEXT NOT NULL,
  merkle_root TEXT NOT NULL,
  counts TEXT NOT NULL DEFAULT '{}',
  trigger TEXT NOT NULL,          -- auto | manual | pre_restore
  size_bytes INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS backup_changesets (
  id TEXT PRIMARY KEY,
  device_serial TEXT NOT NULL,
  seq INTEGER NOT NULL,
  parent_seq INTEGER NOT NULL,
  path TEXT NOT NULL,
  op_counts TEXT NOT NULL DEFAULT '{}',
  sha256 TEXT NOT NULL,
  chain_hash TEXT NOT NULL,
  origin TEXT NOT NULL DEFAULT 'sync',   -- sync | restore | manual
  size_bytes INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  UNIQUE(device_serial, seq)
);

CREATE TABLE IF NOT EXISTS backup_snapshots (
  id TEXT PRIMARY KEY,
  device_serial TEXT NOT NULL,
  checkpoint_id TEXT NOT NULL,
  target_seq INTEGER NOT NULL,
  chain_hash TEXT NOT NULL,
  counts TEXT NOT NULL DEFAULT '{}',
  trigger TEXT NOT NULL,          -- auto | manual | pre_restore
  pinned INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS record_history (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  device_serial TEXT NOT NULL,
  data_type TEXT NOT NULL,
  natural_key TEXT NOT NULL,
  seq INTEGER NOT NULL,
  op TEXT NOT NULL,
  content_hash TEXT NOT NULL,
  changeset_id TEXT NOT NULL,
  record_offset INTEGER,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_record_history_item
  ON record_history(device_serial, data_type, natural_key, seq);
```

- **每个 changeset 立即生成一个 `backup_snapshots` 行**（`target_seq = changeset.seq`），无节流；版本历史即所有快照行。
- 快照创建为 O(1) 元数据操作：`chain_hash = BLAKE3(上一 changeset 的 chain_hash || 本 changeset 的 sha256)`；`parent_seq` 为上一个 changeset 的 seq（首个为 0）。
- `record_history` 支撑单条记录版本查询；记录体通过 `changeset_id + record_offset` 定位。
- `backup_checkpoints.merkle_root` = 对检查点物化状态下所有 `type|key|hash` 排序后按行拼接再做 BLAKE3；仅在生成检查点时计算（O(n)），不随每个 changeset 重算。
- 快照完整性由“检查点 Merkle 根 + changeset 哈希链（`sha256`/`chain_hash`）”共同保证；`chain_hash` 用于快速校验 changeset 链未被篡改/乱序。
- 恢复任意版本：取 `target_seq` 之前最近检查点，重放 `seq ∈ (checkpoint.seq, target_seq]` 的 changeset。

### 5.5 保留策略

- **版本/快照与 changeset 默认永久保留**，不自动清理（用户要求记录所有历史）。
- 为了让“最早到最新”的所有版本都能恢复，**初始检查点（`seq = 0`）永久保留**；滚动检查点仅用于加速重放。
- 滚动 `auto` 检查点：每 200 个 changeset 或每 24 小时（以先到为准）生成一个；`pre_restore` 检查点 pinned 且永久保留。除初始检查点与 `pre_restore` 外，旧的滚动检查点在保留最近 3 个之后可回收（不影响任何版本恢复，因为 changeset 与初始检查点都在）。
- 不自动删除任何 changeset。可选后续设置项允许用户手动清理 N 天前的版本（默认关闭）。
- 检查点生成前检查剩余磁盘，空间不足则跳过并记录告警，不删除已有数据。

### 5.6 完整性与 GC

- 新增依赖：`blake3`、`zstd`。
- 校验：重算快照链 `chain_hash`；逐条重算 record 哈希与 changeset `sha256`；检查点重算 Merkle 根并抽检重放结果。
- `verify` 命令/入口用于按需校验单个快照或全部。
- 默认不执行任何 GC。仅在用户显式开启保留窗口并确认清理后，才删除窗口之外的快照元数据与对应 changeset；初始检查点与 pinned 检查点永不删除。

## 6. 恢复到手机

### 6.1 恢复来源与粒度

- **单条恢复**：来自 `record_history`；现有 `versions` 表继续保留给已有的桌面侧删除/恢复记录，单条历史 UI 按时间合并展示两者，写回通道一致。`record_history` 是同步与恢复生成历史的权威来源。
- **整批恢复**：选择一个快照版本，可按数据类型选择，物化出记录集合后写回手机。
- 两种来源共用同一个 `restore_jobs` 与写入通道，且**都必须先经过恢复预览与对比**（见 6.2）再确认执行。

### 6.2 恢复前预览与对比

任何恢复到手机（单条或整批）在写入前必须先进入预览，不允许一键直接写手机：

1. **先同步再预览**：预览前先对设备执行一次 catch-up 扫描（若在线），确保“当前状态”准确；预览结果标注生成时间与“确认前手机可能再次变化，实际写入时逐条按自然键去重，最终以结果文件为准”。
2. **对比对象**：默认“快照/版本 vs 当前状态（本地库，已与手机对齐）”；整批预览可切换到另一个快照做对比；单条恢复展示该记录版本 vs 当前记录。
3. **汇总**：按类型（联系人/短信/通话记录）显示 新增 / 更新（列出差异字段）/ 跳过（已存在且一致）/ 手机有但快照没有（不会被删除，仅提示）。
4. **详细列表与字段级 diff**：
   - 按类型 Tab、搜索、状态筛选、虚拟滚动；大快照（>1 万条）由 Rust 侧分页返回（`preview_restore` 汇总 + `preview_restore_page` 明细），前端不一次性加载全部。
   - 点击任一条展开字段级对比：联系人（姓名、多个号码、邮箱、公司）、短信（地址、正文、date/date_sent、type、read）、通话记录（号码、date、duration、type），变更字段并排显示当前值/快照值；正文只读预览。
   - 复用/扩展现有 `VersionPreview` / `VersionDiffView` 的 diff 展示与本地化文案。
5. **确认门禁**：确认按钮显示“将新增 X 条、更新 Y 条、跳过 Z 条”，并保留短信角色/MMS 不保存/保留已读状态提示；取消不产生任何写入、不切换角色、不创建任务。
6. **可选手机侧 dry-run**：单条或小批量可调用 `RestoreReceiver(dry_run=true)` 只读查询 provider 校验自然键与字段差异，返回 `wouldInsert/wouldUpdate/wouldSkip` 与字段差异；不写任何数据、不需要默认短信角色（需 READ 权限）。大批量以本地对比 + 写入时逐条去重为准。
7. **撤销预览**：恢复完成后“撤销本次恢复”同样先预览 `pre_restore` 快照 vs 当前的反向差异，再执行。
8. 预览本身不创建 changeset/版本、不修改 `restore_ledger`；仅在实际确认执行时创建 `restore_jobs`。

### 6.3 去重与写入策略

- 固定为“按自然键去重、增量补齐”：手机上已存在（自然键命中）则跳过或更新差异字段，不存在才插入；不做清空覆盖。
- 重复执行同一恢复任务保持幂等。

### 6.4 恢复任务表

```sql
CREATE TABLE IF NOT EXISTS restore_jobs (
  id TEXT PRIMARY KEY,
  device_serial TEXT NOT NULL,
  source TEXT NOT NULL,            -- version | snapshot
  source_id TEXT NOT NULL,
  data_types TEXT NOT NULL,        -- JSON 数组
  mode TEXT NOT NULL,              -- single | bulk
  status TEXT NOT NULL,            -- 见状态机
  requested INTEGER NOT NULL DEFAULT 0,
  succeeded INTEGER NOT NULL DEFAULT 0,
  skipped INTEGER NOT NULL DEFAULT 0,
  failed INTEGER NOT NULL DEFAULT 0,
  previous_sms_holder TEXT,
  sms_role_granted_by_adb INTEGER NOT NULL DEFAULT 0,
  error_message TEXT,
  result_json TEXT,
  created_at TEXT NOT NULL,
  started_at TEXT,
  finished_at TEXT
);

CREATE TABLE IF NOT EXISTS restore_ledger (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  device_serial TEXT NOT NULL,
  data_type TEXT NOT NULL,
  natural_key TEXT NOT NULL,
  local_item_id TEXT,
  device_item_id TEXT,
  restore_job_id TEXT NOT NULL,
  restored_at TEXT NOT NULL,
  UNIQUE(device_serial, data_type, natural_key)
);
```

### 6.5 状态机

`pending → checking_permissions → awaiting_sms_role → writing → reconciling → completed | partial | failed | cancelled`

附加状态：
- `interrupted`：写入/等待期间设备断线，保留已处理进度，可在重连后“继续/重试”（幂等，见 8.2）。
- `role_revert_pending`：设备断线或交还失败时保留，下次连接优先自动重试交还。

- 部分条目失败 → `partial`，保留逐条错误；任务可重试。
- 取消/失败/成功都进入交还逻辑（见 6.8）。

### 6.6 传输协议（纯 ADB）

1. 桌面生成 payload：`{job_id, mode, dry_run, items: {contacts: [...], messages: [...], call_logs: [...]}}`。
2. 在手机端预建输入/输出文件：`/data/local/tmp/.droidlink_restore_<job>.json` 与 `/data/local/tmp/.droidlink_restore_result_<job>.json`（沿用 shell 创建 + `chmod 666` 模式；若能力探测失败则改用协商后的备用路径，见 9.1/9.2）。桌面把 payload 写到本地临时文件后用 `adb push` 推到输入路径，再执行一次 `adb shell chmod 666`（避免 push 改变权限），确保 Companion 可读。
3. 广播 `com.droidlink.RESTORE_DATA` 到 `com.droidlink.companion/.data.RestoreReceiver`，附带 `input_path`、`output_path`、`job_id`、`dry_run`。
4. 接收器使用 `goAsync()` + 单线程执行，期间写进度文件 `{state, processed, total}`；桌面轮询进度并等待结果（超时随条数放大，默认 120 秒起，最大 30 分钟）。`dry_run=true` 时只读、返回差异，不写 provider、不切角色。
5. 结果文件：`{inserted, updated, skipped, failed, errorCode?, items: [{key, status, deviceId?, error?}]}`；dry-run 返回 `{wouldInsert, wouldUpdate, wouldSkip, items: [{key, status, diff?}]}`。
6. 桌面 pull 结果后删除两端临时文件；校验 `key` 属于本次 payload 白名单。

### 6.7 Companion 组件与写入器

Manifest 新增：

- 权限：`WRITE_CALL_LOG`、`RECEIVE_SMS`、`RECEIVE_MMS`、`RECEIVE_WAP_PUSH`、`SEND_SMS`；不声明 `WRITE_SMS`（由 SMS 角色授予 `write_sms` app-op）。
- `RestoreReceiver`：`android:permission="android.permission.DUMP"`，action `com.droidlink.RESTORE_DATA`；支持 `dry_run`；写入时对每条记录独立捕获异常并返回逐条状态，不因单条失败中断整批。
- `CapabilitiesReceiver`（或复用 `DataExportReceiver` 的 action）：`DUMP` 权限保护，返回协议版本、SDK、OEM、权限、服务状态、传输路径自测、角色方式等能力对象（见 9.1）。
- `SmsDeliverReceiver`：`android:permission="android.permission.BROADCAST_SMS"`，intent-filter `android.provider.Telephony.SMS_DELIVER`。
- `WapPushReceiver`：`android:permission="android.permission.BROADCAST_WAP_PUSH"`，intent-filter `android.provider.Telephony.WAP_PUSH_DELIVER` + mime `application/vnd.wap.mms-message`。
- `RespondViaMessageService`：`android:permission="android.permission.SEND_RESPOND_VIA_MESSAGE"`，action `android.intent.action.RESPOND_VIA_MESSAGE` + scheme `smsto`。
- `ComposeSmsActivity`：`ACTION_SENDTO`，scheme `sms`、`smsto`、`mms`、`mmsto`（最小可用发送界面）。
- `RequestSmsRoleActivity`：透明 Activity，调用 `RoleManager.createRequestRoleIntent(ROLE_SMS)`。

以上组件同时满足 Android 对默认短信应用资格的清单要求；`SEND_RESPOND_VIA_MESSAGE` 与 `BROADCAST_SMS`/`BROADCAST_WAP_PUSH` 以 receiver/service 的 `android:permission` 形式声明，表示调用方需持有对应权限（系统持有），与现有 `DataExportReceiver` 的 `DUMP` 用法一致。

写入器：

- `ContactWriter`：`ContentProviderOperation` 批量操作，匹配归一化号码（无号码则匹配姓名）；命中则更新差异字段，否则插入 RawContact + Data 行。
- `CallLogWriter`：查询现有 `号码|date|type` 集合去重后插入，设置 `NEW=0`。
- `SmsWriter`：仅当 Companion 是默认短信应用时写入；查询现有 `地址|date|date_sent|type|sha256(body)` 去重；用 `Telephony.Threads.getOrCreateThreadId(address)` 归并会话；默认 `READ=1, SEEN=1`（若用户选择“保留原已读状态”则用记录中的值）；不写 `thread_id` 外键，由系统分配。
- 写入期间 `SmsDeliverReceiver` 把新收到的短信写入 Inbox 并发通知；`WapPushReceiver` 只发“临时接管期间未保存 MMS”通知，不下载/解析 MMS。

错误码：`PERMISSION_DENIED / PATH_REJECTED / INVALID_PAYLOAD / NOT_DEFAULT_SMS / WRITE_FAILED / TIMEOUT / DEVICE_DISCONNECTED`。

### 6.8 短信临时默认角色流程

1. 读取当前持有者：
   - API ≥ 29：`adb shell cmd role get-role-holders android.app.role.SMS`
   - API < 29：`adb shell settings get secure sms_default_application`
2. 若已是 Companion，跳过申请。
3. 桌面弹窗确认：显示原默认应用、临时接管说明、MMS 不保存提示、保留已读状态选项。
4. 确认后，按能力探测结果（9.1）选择可用方式：
   - API ≥ 29 且 `cmd role` 可用：`adb shell cmd role set-role-holders android.app.role.SMS com.droidlink.companion`
   - API < 29：`adb shell settings put secure sms_default_application com.droidlink.companion`
   - `cmd role`/`settings` 失败或不可用：广播 `com.droidlink.REQUEST_SMS_ROLE` 唤起 `RequestSmsRoleActivity` 的系统弹窗，桌面每秒轮询持有者最长 60 秒；仍失败则展示手动设置引导与系统设置深链。切换后必须回读持有者确认生效。
5. 切换前将 `previous_sms_holder` 与 `sms_role_granted_by_adb` 写入 `restore_jobs` 并提交，保证断线可回滚。
6. 写短信。
7. 无论结果如何都在收尾阶段交还：
   - 原持有者存在且非 Companion：`cmd role set-role-holders android.app.role.SMS <previous>`（<29 用 `settings put`），并校验。
   - 原持有者为空：`cmd role remove-role-holder android.app.role.SMS com.droidlink.companion`，让系统重新选择。
   - 交还失败或设备断线：任务置 `role_revert_pending`，下次连接自动重试；UI 常驻提示。
8. 10 分钟看门狗：任务在 `awaiting_sms_role`/`writing` 停滞超过 10 分钟则强制交还角色并置 `failed`。
9. 若角色是用户手动在手机设置里选的（`sms_role_granted_by_adb = 0`），恢复后仍尝试用 ADB 还原原持有者；失败则提示用户手动改回。

### 6.9 权限预检与授予

- 恢复前通过 `adb shell dumpsys package com.droidlink.companion` 解析已授予权限。
- 缺失时用 `adb shell pm grant com.droidlink.companion <permission>` 尝试授予：`WRITE_CONTACTS`、`WRITE_CALL_LOG`、`READ_SMS`、`RECEIVE_SMS`、`READ_CONTACTS`、`READ_CALL_LOG`。
- 授予失败则通过 Companion 弹窗请求，桌面等待并重检。

### 6.10 恢复后对账

1. 结果中的每条记录按 `(device_serial, data_type, natural_key)` 更新 `restore_ledger` 与本地库：
   - 若本地同自然键行存在但设备 id 不同：迁移本地行到返回的设备 id；
   - 若本地不存在：插入。
2. 追加一个 `origin=restore` 的 changeset 并生成版本。
3. 若本地库被修改，再执行一次受影响类型的增量同步；恢复期间暂停的 watcher 在此之后恢复。

## 7. UI 与 i18n

### 7.1 页面与入口

- 侧边栏新增“备份与恢复”页面（`BackupRestore.tsx`），两个 Tab：
  - **快照**：版本/快照时间线（时间、触发类型、条数、大小、pinned 标记）、立即备份、长按/操作菜单“恢复到手机”、选择快照与数据类型、磁盘占用、手动清理入口（默认隐藏/禁用自动清理）。
  - **恢复记录**：`restore_jobs` 列表、状态（含 `interrupted` / `role_revert_pending`）、成功/跳过/失败数、失败明细展开、继续/重试、`role_revert_pending` 常驻提示与“立即还原默认短信应用”。
- **恢复预览页/弹窗**（见 6.2）：点击“恢复到手机”先进入预览，而不是直接写手机：
  - 自动 catch-up 同步后展示汇总（新增/更新/跳过/手机有但快照没有）；按类型 Tab、搜索/筛选、虚拟滚动列表；点击条目展开字段级左右对比（当前 vs 快照）；大快照分页加载。
  - 支持“快照 vs 当前状态”“快照 vs 另一个快照”切换；显示生成时间与“手机可能已变化”提示。
  - 底部确认按钮显示“将新增 X / 更新 Y / 跳过 Z”，附自然键去重、仅增量补齐、短信角色与 MMS 提示、保留已读状态选项；取消无副作用。
- 单条恢复：在 Contacts / Messages / CallLogs / VersionHistory 的版本操作中增加“恢复到手机”，先展示该条记录的字段级 diff 预览，再走确认/角色流程。
- 权限弹窗：列出缺口权限并提供“授予并继续”。
- 角色手动引导：步骤说明 + “重新检测” + 打开默认应用设置深链。
- 进度：阶段条 `预览 → 检查权限 → 短信角色 → 写入中 n/N → 对账`，可取消；取消后提示角色交还结果。
- 完成摘要：`inserted/updated/skipped/failed` + “撤销本次恢复”（先预览 `pre_restore` 快照 vs 当前的反向 diff，再执行）。
- 设置页：`auto_sync` 开关保留，默认关闭；描述改为“开启后变化即同步（事件驱动），关闭时仅手动同步/校验”。高级同步设置可调 `change_quiet_ms`、`change_max_delay_ms`、`min_sync_interval_ms`、批量沉降阈值、`rescan_interval_s`；展示 watcher/服务状态、上次扫描时间、当前是否处于批量沉降或降级模式。

### 7.2 i18n

- 7 个 locale：`en`、`zh`、`ja`、`ko`、`ru`、`de`、`ar` 全部补齐新 key。
- `src/i18n/locales.test.ts` 的 key 对齐测试必须通过。

## 8. 健壮性与断线恢复（参考 Syncthing）

原则：**任何时刻中断都不丢游标、不产生半成品历史、不把手机留在临时默认短信应用状态**；所有跨 USB 步骤都可重试且幂等，重试不依赖内存状态，全部从持久化的任务/游标恢复。

### 8.1 连接状态机与心跳

`disconnected → detected → verifying → catching_up → watching ↔ syncing → degraded`

- **detected**：现有 DeviceMonitor 发现设备；校验硬件序列号与已绑定设备一致，防止串设备；序列号变化需用户确认。
- **verifying**：探测 Companion 是否安装、协议版本、服务是否运行、权限/能力（见 9.1）、传输路径自测；不兼容版本禁止恢复并提示升级。
- **catching_up**：先读 `change_seq`；若 `seq` 回退、文件缺失、Companion 重装 → 全量校验；否则执行一次增量 catch-up 扫描（补离线期间及观察器失效期间的变化）；若存在待交还的短信角色 → 最优先交还。
- **watching**：启动 watcher 与周期扫描定时器（计时从最后一次成功扫描起算）。
- **degraded**：watcher 连续失败或 Companion 服务被系统杀掉时，降级为周期/手动扫描并在 UI 明确标示原因，不假装实时同步。

watcher 常驻 `adb shell` 每 15 秒输出一次心跳；超过 30 秒无输出视为僵死，杀掉重连并触发一次 catch-up。所有 ADB 调用（连接、读取、广播、等待结果、pull）都必须有超时，禁止无限阻塞。

### 8.2 断线与重连语义

断线（USB 拔出、adb 掉线、设备休眠/唤醒、授权撤销、Companion 崩溃）时：

- 立即停止 watcher、中止 in-flight ADB 调用；该设备的同步/扫描标记中断，不并发启动新任务。
- **同步**：读取手机在 DB 事务之前完成；事务提交内容为“应用 upsert + changeset/快照/record_history 元数据 + `synced_seq`”且不依赖 USB。断线或事务失败时全部回滚，`synced_seq` 不推进；已写出的孤立 changeset 临时文件在启动/重连时清理。重连后从同一游标重做，天然幂等。
- **恢复任务**：状态与进度每阶段持久化。`writing` 中断置 `interrupted`（错误 `DEVICE_DISCONNECTED`），保留已处理数量；若结果文件已生成则重连后先拉取对账。重试/继续沿用同一 payload 与自然键去重，是幂等的。
- **短信角色**：无论断线、失败还是取消，只要 Companion 仍可能是默认短信应用或任务处于 `role_revert_pending`，重连后第一件事就是交还角色，然后才处理其他任务；交还失败保持 `role_revert_pending` 并 UI 常驻提示。
- **手机侧观察器可能在离线期间停止**（服务被杀、重启、应用数据被清），因此重连**总是**执行 catch-up 扫描，不依赖 `seq` 是否变化。
- Companion 错误码映射为本地化提示；部分成功任务标记 `partial`，逐条保留错误并可重试。

重连（自动）步骤：

1. 校验设备序列号与绑定信息。
2. 能力/权限/服务状态探测；缺失权限按 6.9 预检授予；协议不兼容则提示升级并禁止恢复。
3. 若 `role_revert_pending` 或短信角色仍是 Companion → 先交还并校验。
4. 清理残留临时文件；拉取已存在的恢复结果文件并对账。
5. 恢复未完成任务状态（`interrupted` 展示“继续/重试”）。
6. 执行 catch-up 扫描；成功后启动 watcher 与周期扫描计时。

### 8.3 重试、退避与幂等

- 瞬时 ADB 错误使用指数退避 + 抖动（1s → 2s → 4s … 上限 30s），成功后重置；连续失败进入 `degraded` 并展示原因，不忙等。
- 仅重试幂等步骤：读取、扫描、自然键 upsert、整批重算 changeset 并事务提交、同一恢复 payload 重放（已存在键跳过）。角色切换前必须先查询当前持有者，不能把 Companion 当原持有者写回。
- 任何阶段失败都不推进 `synced_seq`，不生成快照版本。
- 同一设备严格串行执行同步/扫描/恢复写入；恢复写入期间暂停 watcher 与事件同步，对账完成后恢复。
- Companion 服务被 OEM 杀掉：重连时检测并尝试拉起；仍失败则进入 `degraded`，由周期扫描补漏并提示用户（处理方式见 9.2）。

### 8.4 备份引擎崩溃一致性

- changeset 文件：临时文件 → fsync → 原子 rename；DB 元数据与业务 upsert 在同一 SQLite 事务提交；启动/重连时清理无 DB 引用的孤立/临时文件（或按磁盘补齐 DB 引用）。
- 启动/重连时比较 `synced_seq` 与手机 `change_seq`；回退/缺失/重装触发全量校验并重建自然键去重。
- 检查点生成前检查剩余磁盘，不足则告警并跳过，不删除历史数据。
- Windows 下原子 rename 可能因目标文件被占用失败：短重试后报错，不静默降级为直接覆盖。

## 9. Android 跨机型适配风险与应对

总体原则：**能力探测优先、少假设、每一步有降级链、所有写入可按条失败可重试**。桌面不按机型硬编码分支，而是按 Companion 上报的能力选择路径。

### 9.1 能力探测

`CapabilitiesReceiver` 返回（桌面每次连接/重连刷新并缓存）：

```json
{
  "protocolVersion": 1,
  "androidSdk": 33,
  "oem": "Xiaomi",
  "serviceRunning": true,
  "permissions": {"read_sms": true, "write_contacts": true, "write_call_log": false},
  "transport": {"primaryOk": true, "fallbackPath": "/sdcard/Android/data/com.droidlink.companion/files/droidlink", "selfTestOk": true},
  "role": {"defaultSmsPackage": "com.android.mms", "methods": ["cmd", "dialog", "manual"], "isCompanion": false},
  "storageFreeBytes": 1234567890,
  "users": 1
}
```

- **传输路径自测**：Companion 启动时对 `/data/local/tmp/.droidlink_*` 做一次写→读→删自测；失败则使用备用路径（应用外部文件目录），桌面按协商路径推/拉文件并同样 `chmod`。
- **角色方式**：逐项探测 `cmd role`（Android 10+，捕获退出码）→ `<29` 的 `settings put` → Companion `RoleManager` 弹窗 → 手动引导。
- **权限**：`pm grant` 探针 + `dumpsys package` 结果；失败则走 Companion 运行时弹窗或手动设置。
- **协议版本**：不匹配时只读同步可用、恢复禁用，提示升级 Companion。
- Companion 自身采集 `android.os.Build.MANUFACTURER/BRAND/MODEL/SDK_INT`，仅用于诊断与降级决策。

### 9.2 高风险适配点与降级

| 风险点 | 典型机型/原因 | 应对 |
| --- | --- | --- |
| 默认短信角色切换失败 | OEM 限制 `cmd role`（MIUI/HyperOS、EMUI/HarmonyOS、ColorOS、OneUI 等）；`settings` 键只读或异常；Android 10+ 角色校验不通过；锁屏/前台限制 | 多级降级链（9.1）；每次切换后回读持有者验证；失败展示手动设置引导与深链；任何情况下先记录 `previous_sms_holder` 再切换，断线可回滚 |
| 后台服务/观察器被杀 | 国产 ROM 省电策略、自启动限制、Android 12+ 前台服务限制；观察器停止导致 `seq` 不增长 | 重连检查服务状态并尝试拉起；引导用户关闭电池优化/允许自启动（可尝试 `dumpsys deviceidle whitelist +<pkg>`，失败不阻塞）；周期扫描 + 启动/重连 catch-up 补漏；UI 显示降级状态 |
| `/data/local/tmp` 应用不可读写 | Android 新版本 SELinux 对 `untrusted_app` 访问 `shell_data_file` 限制；`chmod 666` 不足以保证 | Companion 启动自测并上报；失败切换备用路径（`/sdcard/Android/data/.../files/droidlink`）并完成双向推/拉自测；恢复路径也需通过自测 |
| `content query` 文本解析差异 | 无 Companion 的降级读取；不同 Android/OEM 输出格式、正文含逗号/等号/换行、null 表示不同 | 同步以 Companion 导出为主路径；CLI 仅作应急只读并校验条数/总哈希，解析失败明确报错，不写入半截数据 |
| 运行时权限授予失败 | `pm grant` 对 `WRITE_CALL_LOG`/短信/联系人权限受 OEM/系统策略限制；Android 11+ 长期未用自动撤销；Android 13+ 通知权限影响临时短信通知 | 预检并分级授予（ADB → Companion 弹窗 → 手动设置引导）；每次连接重检权限；缺失写权限时只预览不写入；短信恢复前确保 `POST_NOTIFICATIONS` |
| 联系人 provider 差异 | 部分机型无本地账户或隐藏本地账户；Google/SIM 账户只读；RawContact 插入失败；聚合导致重复；批量操作上限 | 优先本地账户/空账户插入 RawContact + Data；分批限制大小；每条独立捕获异常并返回逐条状态；自然键去重；写后回读校验 |
| 通话记录 provider 差异 | `WRITE_CALL_LOG` 被部分 ROM 拒绝或写入被忽略；双卡 `PHONE_ACCOUNT_ID`/订阅字段差异；voicemail/blocked 类型差异 | 只写最小字段，不设置订阅/SIM 字段；每条独立状态；写后按自然键回读；失败不阻塞其他条 |
| 短信 provider/线程差异 | 双卡；RCS 不在 `content://sms`；`date_sent` 可能为 0；`Threads.getOrCreateThreadId` 行为；切换角色后 app-op 生效时序；OEM 自定义短信应用 | 切换角色后等待/校验持有者与 `write_sms` app-op；仅写 SMS 文本；缺省 `date_sent=0`；线程由系统创建；逐条状态与回读；角色恢复写完再做 |
| 多用户/工作资料/双开 | adb 默认 user 0；工作资料/平行空间中的 Companion 收不到广播、数据隔离 | 仅支持主用户（user 0）；检测多用户时提示不支持并说明 |
| 号码/时间规范化差异 | 国际区号、短号、格式化、秒/毫秒或时区差异导致自然键不匹配或误判重复 | 统一数字+`+` 归一化并保留原始值；时间统一为毫秒（异常值告警）；自然键包含类型/时长等；单测覆盖；不跨类型合并 |
| ADB 环境差异 | MIUI 需“USB 调试（安全设置）”才能 `pm grant`/`cmd`；锁屏拦截部分命令；厂商 adb 实现差异；授权被撤销 | 连接预检给出具体开启指引；按能力而非设备名分支；失败重试/降级；序列号绑定 |
| Android 版本差异 | Android 8/9 无 RoleManager/`cmd role`；Android 10+ 角色机制；Android 13+ 通知权限；Android 14+ 前台服务类型 | 按 `androidSdk` 分支；能力探测驱动；测试矩阵覆盖 API 26–35 |
| 存储与编码 | 手机存储满导致写入失败；emoji/多语言/换行正文 | 预检剩余空间；逐条失败不中断；全链路 UTF-8 + JSON 转义；BLAKE3 对 UTF-8 字节 |

后续持续维护：每类风险都有对应错误码与降级路径，新增机型问题优先通过能力探测/降级解决，不扩大机型白名单。

## 10. 安全

- `RestoreReceiver` 使用 `android:permission="android.permission.DUMP"`，只接受 ADB shell 调用。
- 路径白名单：主路径 `/data/local/tmp/.droidlink_` 前缀，或协商后的备用路径 `<Companion 外部文件目录>/.droidlink_` 前缀，且不含 `..`；payload 限制大小、校验 JSON schema 与字段白名单。
- 保持零网络：不新增 INTERNET 权限，不引入端口、`adb forward/reverse`。
- 恢复是唯一写手机路径；同步线程无写设备调用。
- 日志不输出短信正文、电话号码等敏感内容。

## 11. 测试

- Rust 单测：
  - 自然键归一化与哈希；确定性 JSON 序列化。
  - 同步前后数据 → ChangeOp 生成；changeset 读回；`chain_hash` 链校验。
  - 检查点 + changeset 重放物化结果与全量状态一致；Merkle 根重算。
  - 每个 changeset 生成一个快照版本；默认不清理任何 changeset。
  - 调度器：quiet 重置与 max delay 上限、cooldown、批量变更检测/沉降、`pending` 尾随合并、单飞、周期随机化；不产生并发任务。
  - 连接状态机：断线中止、重连 catch-up、`seq` 回退/缺失、`interrupted` 恢复、角色交还优先；退避与 `degraded`。
  - 预览 diff：快照物化对比汇总、分页、字段级 diff、dry-run 结果合并、撤销反向预览；预览不产生任务/changeset。
  - 能力对象解析与降级路径选择（路径/角色/权限）；`cmd role`/`settings` 输出解析；角色状态机转移；`role_revert_pending` 恢复。
  - payload schema/路径校验；错误码映射。
- 集成测试（tempfile + SQLite）：
  - 多轮增删改 → changeset → 任意时间点物化 → 与历史一致。
  - 模拟恢复后系统分配新 `_id` → 同步合并 → 本地无重复行。
  - 崩溃注入：changeset 文件已写但事务未提交 → 启动清理孤立文件、`synced_seq` 未推进、重做后历史一致。
  - 同步中断/恢复中断/重试幂等；重连时角色交还先于恢复继续。
- Companion 单测：writer 去重、payload 解析与 dry-run、路径白名单、传输自测与备用路径、逐条异常隔离、`SmsDeliverReceiver` 落库、能力上报、角色检测。
- 前端：vitest 覆盖预览/字段 diff/分页列表、确认/进度/状态映射组件；i18n parity 测试。
- 手工 E2E 矩阵：Android 8/9（无 RoleManager）、10–13、14+；AOSP/Pixel、小米、华为、三星、OPPO、vivo 等 OEM；OEM 角色切换失败兜底；`/data/local/tmp` 不可读写时的备用路径；其他软件批量写入/清空触发沉降；恢复中拔线/重连/取消/重试；MMS 告警提示。

## 12. 实施阶段

1. **备份引擎基础**：schema 迁移、`natural_key` 回填、同步 upsert 自然键合并、`SyncEngine` 产出 changeset、`chain_hash`、检查点/重放/版本生成/verify + 单测。
2. **事件驱动同步与调度**：Companion `change_seq` 升级、桌面常驻 watcher + 心跳/watchdog、聚合/冷却/批量沉降/单飞队列、周期补漏扫描；移除 5 秒广播轮询；`auto_sync` 保持默认关闭；能力探测与降级状态。
3. **恢复核心与预览**：`restore` 模块、`RestoreReceiver`（含 dry-run）、`ContactWriter`/`CallLogWriter`、权限预检、快照物化对比与分页 diff、单条/整批预览 UI 与确认门禁。
4. **短信角色**：角色状态机、`SmsDeliverReceiver`/`WapPushReceiver`/`ComposeSmsActivity`/`RespondViaMessageService`/`RequestSmsRoleActivity`、看门狗、断线优先交还与 `role_revert_pending`。
5. **整批恢复与记录 UI**：备份与恢复页、恢复记录（`interrupted` 继续/重试）、`pre_restore` 快照与撤销预览、进度/取消。
6. **健壮性与适配加固**：断线/崩溃注入测试、备用路径与角色/权限降级链、OEM E2E 矩阵。
7. **收尾**：7 语言 i18n、安全加固、文档更新。

## 13. 开放项

- 暂不支持 MMS；后续如需支持，另立设计处理 WAP push 解析、附件存储与 FastCDC 块存储。
- 记录体全局去重（`record_objects/` CAS）为可选二期优化，当前 changeset 内联 + zstd 已满足体积目标。
