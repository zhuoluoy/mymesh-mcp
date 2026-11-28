use super::client::{BarkClient, BarkLevel, BarkPushParams};
use crate::mcp::MyMeshServer;
use rmcp::{
    ErrorData as McpError,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars::{self, JsonSchema},
    tool, tool_router,
};
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BarkPushMessageRequest {
    /// 推送消息正文内容（必填，支持 `\n` 换行）
    pub body: String,

    /// 通知标题（可选，粗体展示；不填则回退为服务端配置的默认标题，或仅显示正文）
    #[serde(default)]
    pub title: Option<String>,

    /// 通知副标题（可选）
    #[serde(default)]
    pub subtitle: Option<String>,

    /// 通知中断级别：active（默认亮屏）、timeSensitive（时效性通知，可突破专注模式）、passive（静默加入列表）、critical（紧急警告，忽略静音强制响铃）
    #[serde(default)]
    pub level: Option<BarkLevel>,

    /// 点击通知后在 iPhone 打开的跳转链接（可选，支持 https:// 或 shortcuts:// 等 URL Scheme）
    #[serde(default)]
    pub url: Option<String>,

    /// 下拉通知点击“复制”时写入剪贴板的指定文本（可选，适合验证码、口令或地址）
    #[serde(default)]
    pub copy: Option<String>,

    /// 收到通知时是否自动将内容复制到 iPhone 剪贴板（默认 false）
    #[serde(default)]
    pub auto_copy: Option<bool>,

    /// iOS 通知中心分组名称（可选，同组通知将折叠归类）
    #[serde(default)]
    pub group: Option<String>,

    /// 自定义提示音名称（可选，如 alarm、bell、glass、minuet 等）
    #[serde(default)]
    pub sound: Option<String>,

    /// 自定义通知图标图片 URL（可选，iOS 15+）
    #[serde(default)]
    pub icon: Option<String>,

    /// App 角标数字（可选）
    #[serde(default)]
    pub badge: Option<u32>,

    /// 是否持续响铃约 30 秒做强提醒（默认 false）
    #[serde(default)]
    pub call: Option<bool>,

    /// 紧急警告（critical）音量 0-10（可选，默认 5）
    #[serde(default)]
    pub volume: Option<u8>,

    /// 是否保存到 Bark App 本地历史消息列表（可选）
    #[serde(default)]
    pub is_archive: Option<bool>,

    /// 目标设备别名（可选；不填默认推送至主 iPhone，填 "all" 推送至所有已配置设备）
    #[serde(default)]
    pub device: Option<String>,
}

impl MyMeshServer {
    fn build_bark_client(&self) -> Result<BarkClient, String> {
        BarkClient::new(self.config.bark.server_url.clone())
            .map_err(|e| format!("Failed to initialize Bark push client: {e}"))
    }
}

#[tool_router(router = bark_tool_router, vis = "pub(crate)")]
impl MyMeshServer {
    #[tool(
        description = "通过 Bark (Apple APNs) 向用户的 iPhone / iOS 设备即时推送消息通知，支持标题、副标题、时效性/紧急通知级别、点击跳转链接、自动复制剪贴板与持续响铃。",
        annotations(
            title = "Bark: 向 iPhone 推送消息通知",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn bark_push_message(
        &self,
        Parameters(req): Parameters<BarkPushMessageRequest>,
    ) -> Result<CallToolResult, McpError> {
        let resolved = match self.config.bark.resolve_targets(req.device.as_deref()) {
            Ok(targets) => targets,
            Err(msg) => return Ok(CallToolResult::error(vec![ContentBlock::text(msg)])),
        };

        let client = match self.build_bark_client() {
            Ok(c) => c,
            Err(msg) => return Ok(CallToolResult::error(vec![ContentBlock::text(msg)])),
        };

        let (target_aliases, device_keys): (Vec<String>, Vec<String>) =
            resolved.into_iter().unzip();

        let title = req
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| self.config.bark.default_title.clone());

        let group = req
            .group
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| self.config.bark.default_group.clone());

        let params = BarkPushParams {
            device_keys,
            target_aliases,
            body: req.body,
            title,
            subtitle: req.subtitle,
            level: req.level,
            url: req.url,
            copy: req.copy,
            auto_copy: req.auto_copy,
            group,
            sound: req.sound,
            icon: req.icon,
            badge: req.badge,
            call: req.call,
            volume: req.volume,
            is_archive: req.is_archive,
        };

        match client.push(params).await {
            Ok(receipt) => {
                let json = serde_json::to_string_pretty(&receipt)
                    .unwrap_or_else(|_| format!("{receipt:?}"));
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "已通过 Bark 成功向 iPhone 推送消息（目标: {}）！\n{}",
                    receipt.targets.join(", "),
                    json
                ))]))
            }
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "向 iPhone 推送 Bark 消息失败: {e}"
            ))])),
        }
    }
}
