# MyMesh (`mymesh-mcp`)

**MyMesh** 是使用 Rust + 官方 `rmcp` SDK + `axum` 构建的 **个人互联网服务统一网格（Personal Internet Services Mesh）MCP 服务器**。它将分散在不同云平台上的个人互联网账号（iCloud、邮箱、待办、笔记、通知等）编织成一个统一、轻量、无状态的远程 MCP 入口，原生支持一键部署到 **Google Cloud Run**。

---

## 核心设计亮点

1. **模块化多服务网格架构 (`src/services/<provider>/`)**
   - 每个厂商连接器独立封装配置与 `ToolRouter`，通过统一 `<provider>_<action>` 规范命名工具（如 `icloud_add_family_event`、`gmail_...`），支持同时接入多个同类平台而不冲突。
2. **按需动态暴露工具（节省上下文 Token、防误调）**
   - 仅当某个个人服务的凭证已完成配置时，才向 AI 客户端挂载暴露该厂商的工具；始终内置 `mymesh_status` 工具用于查看各服务接入状态。
3. **环境变量 / Secret Manager 独立密钥 / 单 JSON 密钥灵活支持**
   - 支持直接挂载 Secret Manager 中的独立密钥（如 `icloud-username`、`icloud-password`），也支持通过单个 `MYMESH_CONFIG_JSON` 统一管理所有个人服务配置。
4. **Google Cloud Run 原生无状态设计**
   - 默认启用无状态 Streamable HTTP 模式，天然适配 Cloud Run 水平扩缩容与缩容至 0（Scale-to-Zero）。
   - 提供 `/health` 服务网格状态探针、Bearer Token 鉴权中间件、`SIGTERM` 优雅停机及多阶段 `distroless` 最小化安全镜像。

---

## 当前已内置服务与工具

### 系统核心 (`core`)
- `mymesh_status`：查看 MyMesh 当前运行状态、默认时区，以及各个人互联网服务的启用情况与已挂载工具。

### Apple iCloud (`icloud_*`)
> 需配置 `ICLOUD_USERNAME` + `ICLOUD_PASSWORD`（在 [appleid.apple.com](https://appleid.apple.com) 生成的 App 专用密码）或 `MYMESH_CONFIG_JSON` 中的 `icloud` 字段。
- `icloud_add_family_event`：连接 iCloud CalDAV，自动发现并锁定 **“家庭” / `Family`** 共享日历创建日程（未传 `end_time` 默认持续 60 分钟，支持中文 75 字节安全折行、本地时区解析及全天事件）。
- `icloud_list_calendars`：列出当前 iCloud 账户下所有支持 `VEVENT` 的日历（自动过滤 `Inbox` 与 `VTODO` 提醒事项列表）。
- `icloud_add_calendar_event`：向指定名称的 iCloud 日历添加日程事件。
- `icloud_list_calendar_events`：查询家庭共享日历或指定日历在给定时间段内的日程。

---

## 本地运行与测试

```powershell
cp .env.example .env

# 启动 Streamable HTTP 服务（默认 http://0.0.0.0:8080/mcp）
cargo run

# 或以本地 stdio 模式启动
cargo run -- --stdio

# 运行全部单元测试与端到端测试
cargo test
```

---

## 部署到 Google Cloud Run（`us-west1` + Secret Manager）

> **注意**：Cloud Run 是**区域级（Regional）**服务，对应可用区 `us-west1-c` 的 Cloud Run 区域为 **`us-west1`**（部署脚本已默认设为 `us-west1`，并会自动转换误传的可用区后缀）。

### 1. 确认服务账号具备 Secret Manager 读取权限

在部署前，请确保 Cloud Run 运行时服务账号（默认为 `<PROJECT_NUMBER>-compute@developer.gserviceaccount.com` 或你自定义的服务账号）对 Secret Manager 中的 `icloud-username` 和 `icloud-password` 拥有 **`Secret Manager Secret Accessor` (`roles/secretmanager.secretAccessor`)** 权限。

### 2. 一键源码部署（默认自动挂载 `icloud-username` 与 `icloud-password`）

**Windows PowerShell (`deploy.ps1`)：**

```powershell
# 可选：若开启公网访问，建议同时设置 Bearer 鉴权密钥（或传入 -AuthTokenSecret <secret-name>）
$env:MYMESH_AUTH_TOKEN = "your-strong-random-token"

.\deploy.ps1 -ProjectId "<你的GCP_PROJECT_ID>" -Region us-west1 -AllowUnauthenticated
```

**Cloud Shell / Linux / macOS (`deploy.sh`)：**

```bash
export MYMESH_AUTH_TOKEN="your-strong-random-token"
PROJECT_ID="<你的GCP_PROJECT_ID>" REGION="us-west1" ALLOW_UNAUTH="true" bash ./deploy.sh
```

> 若后续接入了更多个人服务并合并为单个 JSON Secret，也可传 `-ConfigSecret mymesh-config-json`（或 `CONFIG_SECRET=mymesh-config-json`）切换为单 JSON 密钥挂载。

---

## 在 MCP 客户端中接入 MyMesh

```json
{
  "mcpServers": {
    "mymesh": {
      "url": "https://mymesh-mcp-xxxxxx-uw.a.run.app/mcp",
      "headers": {
        "Authorization": "Bearer your-strong-random-token"
      }
    }
  }
}
```
