# API Key 管理脚本说明

`scripts/manage_api_keys.py` —— 管理 llm_api_converter 网关的 API key（存储在 DynamoDB）。

核心用途：**轮换（rotate）一个泄露/过期的 key** —— 生成继承原属性的新 key，并停用旧 key。

---

## 背景

网关的鉴权逻辑（`src/middleware/auth.rs` → `src/db/repositories/api_key.rs`）从 DynamoDB
的 API-key 表中校验 `x-api-key` / `Authorization: Bearer`。本脚本直接读写该表，表结构与
`src/db/models.rs` 的 `ApiKey` 一致：

| 属性 | 类型 | 说明 |
|------|------|------|
| `api_key` | S | **分区键**，格式 `sk-<uuid>` |
| `user_id` | S | 所属用户标识 |
| `name` | S | 人类可读名称 |
| `is_active` | BOOL | 是否启用（`false` → 鉴权拒绝） |
| `rate_limit` | N | 每窗口请求数限流（`<=0` 会回退到全局默认，需大值表示"无限"） |
| `service_tier` | S | 计费档位（`default` / `flex` / `priority` / `reserved`） |
| `created_at` / `updated_at` | N | Unix 时间戳 |
| `monthly_budget` / `budget_used*` | N | 可选，月度预算与用量 |
| `deactivated_reason` | S | 停用原因（如 `leaked`） |

---

## 前置条件

在**目标账号**的环境中执行（key 表所在的 AWS 账号）：

```bash
pip install boto3
# 配置 AWS 凭证：aws configure / 环境变量 / IAM role
# 凭证需对 DynamoDB 表有 GetItem / PutItem / UpdateItem / DeleteItem / Scan 权限
```

---

## 全局参数

| 参数 | 必填 | 默认 | 说明 |
|------|------|------|------|
| `--region` | ✅ | — | key 表所在 AWS 区域，如 `us-east-1` |
| `--table` | | `anthropic-proxy-api-keys` | 表名 |

---

## 命令

### `rotate` —— 轮换 key（主要用途）

生成新 key（继承旧 key 的 user_id / service_tier / rate_limit / 预算上限等属性，
重置用量计数），并停用旧 key。

```bash
python scripts/manage_api_keys.py rotate \
  --region us-east-1 \
  --old sk-XXXX-OLD-KEY-TO-ROTATE \
  --reason leaked
```

| 参数 | 说明 |
|------|------|
| `--old` | **必填**，要轮换掉的旧 key |
| `--new` | 指定新 key 字符串（默认自动生成 `sk-<uuid>`） |
| `--name` | 覆盖新 key 的名称 |
| `--reason` | 旧 key 的停用原因（默认 `rotated`） |
| `--keep-old-active` | 只创建新 key，**不**停用旧 key |

执行后打印新 key —— 立即更新客户端的 `ANTHROPIC_API_KEY` / `x-api-key`。

### `create` —— 新建 key

```bash
python scripts/manage_api_keys.py create \
  --region us-east-1 \
  --user-id alice --name "alice-default" --rate-limit 100
```

| 参数 | 必填 | 默认 | 说明 |
|------|------|------|------|
| `--user-id` | ✅ | — | 所属用户 |
| `--name` | | `<user-id>-key` | 名称 |
| `--key` | | 自动生成 | 指定 key 字符串 |
| `--rate-limit` | | `100` | 限流（无限用极大值，如 `1000000000`） |
| `--service-tier` | | `default` | 计费档位 |
| `--owner-name` / `--role` | | — | 可选元数据 |

### `list` —— 列出所有 key

```bash
python scripts/manage_api_keys.py list --region us-east-1
python scripts/manage_api_keys.py list --region us-east-1 --show-full   # 显示完整 key
```

默认脱敏显示（仅前 12 字符）。

### `deactivate` —— 停用 key（最快止血）

```bash
python scripts/manage_api_keys.py deactivate \
  --region us-east-1 --key sk-... --reason leaked
```

设 `is_active=false`，鉴权立即拒绝该 key。

### `delete` —— 永久删除

```bash
python scripts/manage_api_keys.py delete --region us-east-1 --key sk-...
python scripts/manage_api_keys.py delete --region us-east-1 --key sk-... --yes  # 跳过确认
```

---

## 典型场景：处理泄露的 key

```bash
# 1) 先看表里有哪些 key
python scripts/manage_api_keys.py list --region us-east-1

# 2) 轮换泄露的 key（一步到位：新 key 继承属性 + 旧 key 停用）
python scripts/manage_api_keys.py rotate \
  --region us-east-1 \
  --old sk-XXXX-OLD-KEY-TO-ROTATE \
  --reason leaked

# 3) 把输出的新 key 更新到客户端
export ANTHROPIC_API_KEY="<新 key>"
```

> 只想立即止血、暂不换新：用 `deactivate`。

---

## 注意事项

- key 创建/轮换后**只在执行时打印一次明文**，无法事后取回 —— 请妥善保存。
- `rate_limit` 设为 `0` 或负数不是"无限"，鉴权会回退到全局默认限流；要"无限"请用极大值（如 `1000000000`）。
- IAM 凭证须对应 key 表所在账号；跨账号需先切换 profile / 假设角色。
- 该脚本不含任何密钥，可安全入库。
