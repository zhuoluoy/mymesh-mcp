# MyMesh (`mymesh-mcp`)

**MyMesh** 是使用 Rust + 官方 `rmcp` SDK + `axum` 构建的 **个人互联网服务统一网格（Personal Internet Services Mesh）MCP 服务器与远端 MCP 聚合网关**。它既内置高性能原生服务连接器（如 Apple iCloud CalDAV），又能将 **任意符合 Streamable HTTP 规范的远端 MCP Server 作为子 MCP（Sub-MCP）** 透明聚合到同一个入口下，原生支持一键部署到 **Google Cloud Run**。

---

## 核心设计亮点

1. **原生连接器 + 远端子 MCP 联邦双引擎**
   - **本地原生服务 (`src/services/`)**：编译进单一二进制，极低延迟访问无官方 MCP 的协议（如 Apple iCloud CalDAV）。
   - **远端子 MCP 聚合中心 (`src/remotes/`)**：通过声明式配置即可把 GitHub、Notion、自建私有 Cloud Run MCP 或 Google 官方远程 MCP 挂载为子节点，全量代理 **Tools、Prompts、Resources 与 Resource Templates**。
2. **统一命名空间与零冲突路由**
   - **Tools & Prompts**：自动映射为 `<id>_<name>`（若上游名称已带 `<id>_` 前缀则自动去重），支持 `include_tools`、`exclude_tools` 与 `read_only` 安全过滤。
   - **Resources & Templates**：自动封装为 `mymesh://<id>/<original_uri>`，确定性 `O(1)` 路由并支持 RFC 6570 动态模板展开。
3. **多模态服务端集中鉴权（零客户端密钥散落）**
   - AI 客户端只需持有 `MYMESH_AUTH_TOKEN` 连接 MyMesh；各上游子 MCP 凭证由 MyMesh 在服务端集中注入：
     - `bearer`：固定令牌、`token_env` 或 `${ENV_VAR}` 引用 Secret Manager 环境变量；
     - `google_id_token`：通过 Cloud Run 元数据服务自动签发并缓存刷新 OIDC Identity Token（无缝调用 `--no-allow-unauthenticated` 私有 Cloud Run 子 MCP）；
     - `google_access_token`：自动签发 Google OAuth2 Access Token 并支持注入 `X-Goog-User-Project`（无缝对接 Google 官方远程 MCP）；
     - 自定义 `headers`：任意请求头及 `${ENV_VAR}` 占位符展开。
4. **故障隔离与 Cloud Run 无状态扩缩容适配**
   - 后台非阻塞预热、TTL 目录缓存、上游 `list_changed` 实时失效感知、单节点独立超时与断线自动重连；任一子 MCP 故障绝不阻塞其他服务或 `/health` 探针。

---

## 内置工具一览

### 系统网格管理
- `mymesh_status`：查看原生服务与所有已配置远端子 MCP 的连接状态、延迟、缓存工具/Prompt/Resource 数量及最近错误。
- `mymesh_refresh_remotes`：当配置了远端子 MCP 时自动启用，支持强制重连并刷新指定 `remote_id` 或全部子 MCP 的目录缓存。

### Apple iCloud (`icloud_*`)
- `icloud_add_family_event`：自动发现并锁定 **“家庭” / `Family`** 共享日历创建日程。
- `icloud_list_calendars`：列出账户下所有支持 `VEVENT` 的日历。
- `icloud_add_calendar_event`：向指定名称的 iCloud 日历添加日程。
- `icloud_list_calendar_events`：按时间窗口查询日历事件。

### Apple iPhone 推送 (`bark_*`)
- `bark_push_message`：通过 **Bark (Apple APNs)** 向你的 iPhone 秒级推送通知消息，支持标题、副标题、中断级别（`active` / `timeSensitive` / `passive` / `critical`）、点击跳转链接（`url`）、自动复制剪贴板（`auto_copy` / `copy`）、持续响铃（`call`）、通知分组（`group`）与多设备别名路由（`device`）。

---

## 挂载任意远端子 MCP 配置示例

你可以通过独立环境变量 `MYMESH_REMOTES_JSON`（推荐与现有的 `icloud-username` / `icloud-password` 独立 Secret 搭配使用），或在 `MYMESH_CONFIG_JSON` 的 `"remotes"` 数组中声明任意数量的子 MCP：

```json
[
  {
    "id": "github",
    "display_name": "GitHub Copilot MCP",
    "url": "https://api.githubcopilot.com/mcp/",
    "auth": {
      "type": "bearer",
      "token_env": "GITHUB_MCP_PAT"
    },
    "exclude_tools": ["delete_repository"],
    "request_timeout_secs": 30,
    "catalog_ttl_secs": 300
  },
  {
    "id": "notes",
    "display_name": "Private Cloud Run Notes MCP",
    "url": "https://notes-mcp-xxxxxx-uw.a.run.app/mcp",
    "auth": {
      "type": "google_id_token"
    }
  },
  {
    "id": "gcloud",
    "display_name": "Google Cloud CLI MCP",
    "url": "https://cloudcli.googleapis.com/mcp",
    "auth": {
      "type": "google_access_token",
      "quota_project": "${GOOGLE_CLOUD_PROJECT}"
    },
    "read_only": true
  }
]
```

---

## 本地运行与测试

```powershell
cp .env.example .env

# 启动 Streamable HTTP 服务（默认 http://0.0.0.0:8080/mcp）
cargo run

# 或以本地 stdio 模式启动
cargo run -- --stdio

# 运行全部单元测试、iCloud 集成测试与多子 MCP 联邦集成测试
cargo test
```

---

## 部署到 Google Cloud Run（`us-west1` + Secret Manager）

> **注意**：Cloud Run 是**区域级（Regional）**服务，对应可用区 `us-west1-c` 的 Cloud Run 区域为 **`us-west1`**（部署脚本已默认设为 `us-west1`）。

### 1. 确认服务账号具备权限
- 对 Secret Manager 中的 `icloud-username`、`icloud-password`、`bark-device-key`（以及子 MCP 所引用的任何 Secret）授予 **`Secret Manager Secret Accessor` (`roles/secretmanager.secretAccessor`)**。
- 若挂载了使用 `google_id_token` 的私有 Cloud Run 子 MCP，为 MyMesh 的运行服务账号授予目标子 MCP 的 **`Cloud Run Invoker` (`roles/run.invoker`)**。

### 2. 配置 Bark iPhone 推送密钥（可选）
1. 在 iPhone App Store 安装免费开源应用 **Bark**，允许通知权限后复制首页的 **Device Key**（或整条示例 URL）。
2. 本地测试时写入 `.env` 中的 `BARK_DEVICE_KEY=<你的Key>`；Cloud Run 部署时可存入 Secret Manager：
   ```powershell
   "你的BarkKey" | gcloud secrets create bark-device-key --data-file=-
   ```

### 3. 一键源码部署

**Windows PowerShell (`deploy.ps1`)：**
```powershell
$env:MYMESH_AUTH_TOKEN = "your-strong-random-token"
.\deploy.ps1 -ProjectId "<你的GCP_PROJECT_ID>" -Region us-west1 -BarkDeviceKeySecret bark-device-key -AllowUnauthenticated
```

**Cloud Shell / Linux / macOS (`deploy.sh`)：**
```bash
export MYMESH_AUTH_TOKEN="your-strong-random-token"
PROJECT_ID="<你的GCP_PROJECT_ID>" REGION="us-west1" BARK_DEVICE_KEY_SECRET="bark-device-key" ALLOW_UNAUTH="true" bash ./deploy.sh
```

---

## 在 MCP 客户端中接入 MyMesh

### 方式一：在 Google Gemini 网页版中接入（OAuth 2.1 自定义关联应用）

MyMesh 内置了无状态单用户 **OAuth 2.1 + PKCE (`S256`) + RFC 9728 / RFC 8414 / RFC 7591 (DCR)** 授权层，当配置了 `MYMESH_AUTH_TOKEN`（或 `MYMESH_OAUTH_PASSWORD`）时自动启用，适配 Cloud Run 缩容至 0 与多实例部署：

1. **启用公网访问重新部署**（所有 `/mcp` 请求仍由 OAuth 2.1 / Bearer 中间件严格鉴权）：
   ```powershell
   .\deploy.ps1 -ProjectId "<你的GCP_PROJECT_ID>" -Region us-west1 -AllowUnauthenticated
   ```
   *(若使用 Bash：`PROJECT_ID="<你的GCP_PROJECT_ID>" REGION="us-west1" ALLOW_UNAUTH="true" bash ./deploy.sh`)*
2. **在 Gemini 网页版添加自定义 MCP**：
   - 打开 `gemini.google.com` -> 设置 -> 关联的应用 -> 添加自定义应用（或 `gemini.google.com/devmode`）。
   - 在 **MCP 服务器网址** 中填入带 `/mcp` 路径的完整地址（**注意末尾必须有 `/mcp`**）：
     ```text
     https://<你的服务域名>.run.app/mcp
     ```
   - 无需展开填写“其他设置”（内置动态客户端注册会自动完成配对）。
   - 点击 **下一步**，在弹出的 MyMesh 授权确认页输入你的管理口令（默认即 `MYMESH_AUTH_TOKEN` / Secret `mymesh-auth-token` 的值，或单独配置的 `MYMESH_OAUTH_PASSWORD`）即可完成绑定。

### 方式二：在 Cursor / Claude / Gemini CLI 等支持自定义 Header 的客户端接入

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
