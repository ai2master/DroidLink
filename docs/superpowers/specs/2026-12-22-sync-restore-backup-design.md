# DroidLink 单向自动同步、增量历史与恢复设计

- 日期：2026-12-22
- 状态：待评审
- 范围：联系人、短信（SMS 文本）、通话记录三类数据的同步、备份快照、恢复到电脑/手机
- 依赖现有模块：`sync`、`db`、`version`、`commands`、Android Companion、`Messages/CallLogs/Contacts/VersionHistory/Settings` 页面

## 1. 目标与非目标

### 1.1 目标

1. **单向同步**：数据只从手机流向电脑。同步引擎不包含任何写设备路径。
2. **事件驱动自动同步**：联系人/短信/通话记录任一发生变化即触发对应类型的同步；定时扫描不再是触发手段。
3. **全量版本历史**：每一次有效变化都生成一个可恢复的版本，默认永久保留全部版本。
4. **恢复到手机**：支持版本历史中的单条记录恢复，以及整批快照恢复；按自然键去重、增量补齐。
5. **短信合规写入**：由于 Android 限制，短信恢复到手机必须临时将 Companion 设为默认短信应用，用户确认后执行，完成后自动交还。
6. **安全模型不变**：零网络、纯 USB ADB、Android 端被动、零 `adb forward/reverse`；恢复接收器只接受持有 `android.permission.DUMP` 的调用方（ADB shell）。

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
- 每次同步/恢复提交后，本地 changeset 与 DB 一致；启动时对账补齐。
- 每个 changeset 生成一个版本（快照指针），默认不删除任何版本。
- 恢复不是同步的一部分；恢复后通过 `restore_ledger` 与自然键对账，避免下一次同步重复插入。
- 恢复到手机期间暂停该设备的事件驱动同步；对账完成后再恢复 watcher。
- Android 端不申请 INTERNET；所有新增组件沿用 DUMP 权限保护与路径白名单。

## 4. 事件驱动单向同步

### 4.1 手机侧事件源

- 扩展现有 `ContentObserverManager`：三类观察器变化后在去抖窗口（约 800ms）结束后写入 `/data/local/tmp/.droidlink_change_seq.json`，内容：

```json
{"seq": 42, "types": ["sms", "call_logs"], "origin": "provider"}
```

- `seq` 单调递增，持久化到 `SharedPreferences`，服务重启后继续；`types` 记录本窗口内变化类型，`origin` 为 `provider` 或 `restore`。
- 观察器自身不执行任何同步或查询，只写小文件。
- 恢复端写入成功后主动 bump `seq` 并标记 `origin: "restore"`。

### 4.2 桌面侧事件消费

- 每个已连接设备启动一个常驻 watcher 进程：`adb shell` 执行长驻循环，持续读取上述小文件，`seq` 改变时输出一行；断线时重连，失败时退化为 1 秒一次读取该文件。
- 收到新 `seq` 后短去抖（1–2 秒），然后根据 `types` 掩码只同步受影响类型。触发完全由 `seq` 驱动，不再用 `EXPORT_CHANGES` 轮询判断是否有变化；`EXPORT_CHANGES` 仅保留给手动“全量校验”。
- 若 `origin == "restore"`：不重复拉取，先走恢复对账流程。
- 不再每 5 秒广播查询三个 provider；旧的 5 秒轮询逻辑移除。
- 周期全量扫描**不再作为后台定时任务**。仅保留：
  - 设备首次连接/应用启动时一次对账；
  - 用户手动点击“全量校验”；
  - 删除阈值保护仍生效。

### 4.3 一次变化到版本的流程

```
provider 变化
  -> ContentObserver（去抖 800ms）
  -> change_seq.json (seq++, types, origin=provider)
  -> 桌面 watcher 感知
  -> 去抖 1~2s
  -> 同步受影响类型（读取手机、写本地 DB、收集 ChangeOp）
  -> DB 事务提交
  -> 追加 changeset（原子 rename）
  -> 更新 record_history
  -> 生成快照版本（checkpoint_id, target_seq）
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
  merkle_root TEXT NOT NULL,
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
- 快照创建为 O(1) 元数据操作。
- `record_history` 支撑单条记录版本查询；记录体通过 `changeset_id + record_offset` 定位。
- `merkle_root` = 对物化状态下所有 `type|key|hash` 排序后按行拼接再做 BLAKE3。
- 恢复任意版本：取 `target_seq` 之前最近检查点，重放 `seq ∈ (checkpoint.seq, target_seq]` 的 changeset。

### 5.5 保留策略

- **版本/快照与 changeset 默认永久保留**，不自动清理（用户要求记录所有历史）。
- 为了让“最早到最新”的所有版本都能恢复，**初始检查点（`seq = 0`）永久保留**；滚动检查点仅用于加速重放。
- 滚动 `auto` 检查点：每 200 个 changeset 或每 24 小时（以先到为准）生成一个；`pre_restore` 检查点 pinned 且永久保留。除初始检查点与 `pre_restore` 外，旧的滚动检查点在保留最近 3 个之后可回收（不影响任何版本恢复，因为 changeset 与初始检查点都在）。
- 不自动删除任何 changeset。可选后续设置项允许用户手动清理 N 天前的版本（默认关闭）。
- 检查点生成前检查剩余磁盘，空间不足则跳过并记录告警，不删除已有数据。

### 5.6 完整性与 GC

- 新增依赖：`blake3`、`zstd`。
- 校验：重算快照 Merkle 根；逐条重算 record 哈希与 changeset `sha256`。
- `verify` 命令/入口用于按需校验单个快照或全部。
- 默认不执行任何 GC。仅在用户显式开启保留窗口并确认清理后，才删除窗口之外的快照元数据与对应 changeset；初始检查点与 pinned 检查点永不删除。

## 6. 恢复到手机

### 6.1 恢复来源与粒度

- **单条恢复**：来自 `record_history`；现有 `versions` 表继续保留给已有的桌面侧删除/恢复记录，单条历史 UI 按时间合并展示两者，写回通道一致。`record_history` 是同步与恢复生成历史的权威来源。
- **整批恢复**：选择一个快照版本，可按数据类型选择，物化出记录集合后写回手机。
- 两种来源共用同一个 `restore_jobs` 与写入通道。

### 6.2 去重与写入策略

- 固定为“按自然键去重、增量补齐”：手机上已存在（自然键命中）则跳过或更新差异字段，不存在才插入；不做清空覆盖。
- 重复执行同一恢复任务保持幂等。

### 6.3 恢复任务表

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

### 6.4 状态机

`pending → checking_permissions → awaiting_sms_role → writing → reconciling → completed | partial | failed | cancelled`

附加状态 `role_revert_pending`：设备断线或交还失败时保留，下次连接自动重试交还。

- 部分条目失败 → `partial`，保留逐条错误；任务可重试。
- 取消/失败/成功都进入交还逻辑（见 6.7）。

### 6.5 传输协议（纯 ADB）

1. 桌面生成 payload：`{job_id, mode, items: {contacts: [...], messages: [...], call_logs: [...]}}`。
2. 在手机端预建输入/输出文件：`/data/local/tmp/.droidlink_restore_<job>.json` 与 `/data/local/tmp/.droidlink_restore_result_<job>.json`（沿用 shell 创建 + `chmod 666` 模式）。桌面把 payload 写到本地临时文件后用 `adb push` 推到输入路径，再执行一次 `adb shell chmod 666`（避免 push 改变权限），确保 Companion 可读。
3. 广播 `com.droidlink.RESTORE_DATA` 到 `com.droidlink.companion/.data.RestoreReceiver`，附带 `input_path`、`output_path`、`job_id`。
4. 接收器使用 `goAsync()` + 单线程执行，期间写进度文件 `{state, processed, total}`；桌面轮询进度并等待结果（超时随条数放大，默认 120 秒起，最大 30 分钟）。
5. 结果文件：`{inserted, updated, skipped, failed, errorCode?, items: [{key, status, deviceId?, error?}]}`。
6. 桌面 pull 结果后删除两端临时文件；校验 `key` 属于本次 payload 白名单。

### 6.6 Companion 组件与写入器

Manifest 新增：

- 权限：`WRITE_CALL_LOG`、`RECEIVE_SMS`、`RECEIVE_MMS`、`RECEIVE_WAP_PUSH`、`SEND_SMS`；不声明 `WRITE_SMS`（由 SMS 角色授予 `write_sms` app-op）。
- `RestoreReceiver`：`android:permission="android.permission.DUMP"`，action `com.droidlink.RESTORE_DATA`。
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

### 6.7 短信临时默认角色流程

1. 读取当前持有者：
   - API ≥ 29：`adb shell cmd role get-role-holders android.app.role.SMS`
   - API < 29：`adb shell settings get secure sms_default_application`
2. 若已是 Companion，跳过申请。
3. 桌面弹窗确认：显示原默认应用、临时接管说明、MMS 不保存提示、保留已读状态选项。
4. 确认后：
   - API ≥ 29：`adb shell cmd role set-role-holders android.app.role.SMS com.droidlink.companion`
   - API < 29：`adb shell settings put secure sms_default_application com.droidlink.companion`
   - 失败则广播 `com.droidlink.REQUEST_SMS_ROLE` 唤起 `RequestSmsRoleActivity` 的系统弹窗，桌面每秒轮询持有者最长 60 秒；仍失败则展示手动设置引导与系统设置深链。
5. 切换前将 `previous_sms_holder` 与 `sms_role_granted_by_adb` 写入 `restore_jobs` 并提交，保证断线可回滚。
6. 写短信。
7. 无论结果如何都在收尾阶段交还：
   - 原持有者存在且非 Companion：`cmd role set-role-holders android.app.role.SMS <previous>`（<29 用 `settings put`），并校验。
   - 原持有者为空：`cmd role remove-role-holder android.app.role.SMS com.droidlink.companion`，让系统重新选择。
   - 交还失败或设备断线：任务置 `role_revert_pending`，下次连接自动重试；UI 常驻提示。
8. 10 分钟看门狗：任务在 `awaiting_sms_role`/`writing` 停滞超过 10 分钟则强制交还角色并置 `failed`。
9. 若角色是用户手动在手机设置里选的（`sms_role_granted_by_adb = 0`），恢复后仍尝试用 ADB 还原原持有者；失败则提示用户手动改回。

### 6.8 权限预检与授予

- 恢复前通过 `adb shell dumpsys package com.droidlink.companion` 解析已授予权限。
- 缺失时用 `adb shell pm grant com.droidlink.companion <permission>` 尝试授予：`WRITE_CONTACTS`、`WRITE_CALL_LOG`、`READ_SMS`、`RECEIVE_SMS`、`READ_CONTACTS`、`READ_CALL_LOG`。
- 授予失败则通过 Companion 弹窗请求，桌面等待并重检。

### 6.9 恢复后对账

1. 结果中的每条记录按 `(device_serial, data_type, natural_key)` 更新 `restore_ledger` 与本地库：
   - 若本地同自然键行存在但设备 id 不同：迁移本地行到返回的设备 id；
   - 若本地不存在：插入。
2. 追加一个 `origin=restore` 的 changeset 并生成版本。
3. 若本地库被修改，再执行一次受影响类型的增量同步；恢复期间暂停的 watcher 在此之后恢复。

## 7. UI 与 i18n

### 7.1 页面与入口

- 侧边栏新增“备份与恢复”页面（`BackupRestore.tsx`），两个 Tab：
  - **快照**：版本/快照时间线（时间、触发类型、条数、大小、pinned 标记）、立即备份、长按/操作菜单“恢复到手机”、选择快照与数据类型、磁盘占用、手动清理入口（默认隐藏/禁用自动清理）。
  - **恢复记录**：`restore_jobs` 列表、状态、成功/跳过/失败数、失败明细展开、重试、`role_revert_pending` 常驻提示与“立即还原默认短信应用”。
- 单条恢复：在 Contacts / Messages / CallLogs / VersionHistory 的版本操作中增加“恢复到手机”，复用确认弹窗与角色流程。
- 确认弹窗：将写入条数、自然键去重说明、仅增量补齐、短信角色与 MMS 提示、保留已读状态选项。
- 权限弹窗：列出缺口权限并提供“授予并继续”。
- 角色手动引导：步骤说明 + “重新检测” + 打开默认应用设置深链。
- 进度：阶段条 `检查权限 → 短信角色 → 写入中 n/N → 对账`，可取消；取消后提示角色交还结果。
- 完成摘要：`inserted/updated/skipped/failed` + “撤销本次恢复”（应用恢复前 `pre_restore` 快照）。
- 设置页：`auto_sync` 开关保留，默认关闭；描述改为“开启后变化即同步（事件驱动），关闭时仅手动同步/校验”。

### 7.2 i18n

- 7 个 locale：`en`、`zh`、`ja`、`ko`、`ru`、`de`、`ar` 全部补齐新 key。
- `src/i18n/locales.test.ts` 的 key 对齐测试必须通过。

## 8. 异常处理与断线恢复

- Companion 错误码映射为本地化提示；部分成功任务标记 `partial`，逐条保留错误并可重试。
- 恢复任务全程持久化；应用启动/设备重连时：
  - `role_revert_pending` → 自动重试交还默认短信角色；
  - `writing` 中断 → 标记为 `failed`（错误 `DEVICE_DISCONNECTED`）并提供重试；重试幂等；
  - 清理残留临时文件。
- 备份引擎写入顺序：先写临时文件并 fsync，再原子 rename，再写 DB 元数据；启动时若 DB 头与磁盘 changeset 不一致，按磁盘补齐或截断孤立临时文件。
- 同步与恢复互斥：恢复期间暂停该设备 watcher/同步；对账完成后恢复。
- 检查点前检查磁盘剩余空间，不足则告警并跳过，不删除历史数据。

## 9. 安全

- `RestoreReceiver` 使用 `android:permission="android.permission.DUMP"`，只接受 ADB shell 调用。
- 路径白名单：`/data/local/tmp/.droidlink_` 前缀且不含 `..`；payload 限制大小、校验 JSON schema 与字段白名单。
- 保持零网络：不新增 INTERNET 权限，不引入端口、`adb forward/reverse`。
- 恢复是唯一写手机路径；同步线程无写设备调用。
- 日志不输出短信正文、电话号码等敏感内容。

## 10. 测试

- Rust 单测：
  - 自然键归一化与哈希；确定性 JSON 序列化。
  - 同步前后数据 → ChangeOp 生成；changeset 读回。
  - 检查点 + changeset 重放物化结果与全量状态一致；Merkle 根重算。
  - 每个 changeset 生成一个快照版本；默认不清理任何 changeset。
  - `cmd role` / `settings` 输出解析；角色状态机转移；`role_revert_pending` 恢复。
  - payload schema/路径校验；错误码映射。
- 集成测试（tempfile + SQLite）：
  - 多轮增删改 → changeset → 任意时间点物化 → 与历史一致。
  - 模拟恢复后系统分配新 `_id` → 同步合并 → 本地无重复行。
  - 恢复中断/重试幂等。
- Companion 单测：writer 去重、payload 解析、路径白名单、`SmsDeliverReceiver` 落库、角色检测。
- 前端：vitest 覆盖确认/进度/状态映射组件；i18n parity 测试。
- 手工 E2E 矩阵：Android 8/9（无 RoleManager）、10–13、14+；OEM 角色切换失败兜底；恢复中断线/取消/重试；MMS 告警提示。

## 11. 实施阶段

1. **备份引擎基础**：schema 迁移、`natural_key` 回填、同步 upsert 自然键合并、`SyncEngine` 产出 changeset、检查点/重放/版本生成/verify + 单测。
2. **事件驱动同步**：Companion `change_seq` 观察器升级、桌面常驻 watcher、移除 5 秒广播轮询与后台定时全量；`auto_sync` 保持默认关闭。
3. **恢复核心**：`restore` 模块、`RestoreReceiver`、`ContactWriter`/`CallLogWriter`、权限预检、单条恢复 UI 与确认弹窗。
4. **短信角色**：角色状态机、`SmsDeliverReceiver`/`WapPushReceiver`/`ComposeSmsActivity`/`RespondViaMessageService`/`RequestSmsRoleActivity`、看门狗与断线回滚。
5. **整批快照恢复 UI**：备份与恢复页、恢复记录、`pre_restore` 快照与撤销、进度/取消。
6. **收尾**：7 语言 i18n、安全加固、E2E 矩阵、文档更新。

## 12. 开放项

- 暂不支持 MMS；后续如需支持，另立设计处理 WAP push 解析、附件存储与 FastCDC 块存储。
- 记录体全局去重（`record_objects/` CAS）为可选二期优化，当前 changeset 内联 + zstd 已满足体积目标。
