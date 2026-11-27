use super::caldav::{
    CalDavClient, NewCalendarEvent, parse_datetime_to_utc, resolve_event_times,
};
use crate::mcp::MyMeshServer;
use chrono::{Duration, Utc};
use rmcp::{
    ErrorData as McpError,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars::{self, JsonSchema},
    tool, tool_router,
};
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ICloudAddFamilyEventRequest {
    /// 事件标题 (Event summary/title), 例如 "家庭聚餐"
    pub summary: String,

    /// 开始时间: 支持 ISO-8601/RFC3339 (如 "2026-11-28T18:00:00+08:00")、
    /// 本地时间 ("2026-11-28 18:00"，使用服务端 DEFAULT_TIMEZONE，默认 Asia/Shanghai)
    /// 或全天日期 ("2026-11-28")
    pub start_time: String,

    /// 结束时间 (可选): 若不传，则默认持续 `duration_minutes` 分钟（默认 60 分钟）
    #[serde(default)]
    pub end_time: Option<String>,

    /// 持续分钟数（当未传 `end_time` 时生效，默认 60）
    #[serde(default)]
    pub duration_minutes: Option<i64>,

    /// 事件详情/备注 (可选)
    #[serde(default)]
    pub description: Option<String>,

    /// 事件地点 (可选), 例如 "家里"
    #[serde(default)]
    pub location: Option<String>,

    /// 是否设为全天事件 (默认 false)
    #[serde(default)]
    pub all_day: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ICloudAddCalendarEventRequest {
    /// 目标 iCloud 日历名称，例如 "Family"、"家庭"、"工作"、"个人"
    pub calendar_name: String,

    /// 事件标题 (Event summary/title)
    pub summary: String,

    /// 开始时间: 支持 RFC3339 ("2026-11-28T18:00:00+08:00")、本地时间 ("2026-11-28 18:00") 或全天日期 ("2026-11-28")
    pub start_time: String,

    /// 结束时间 (可选): 不传则按 `duration_minutes`（默认 60 分钟）自动计算
    #[serde(default)]
    pub end_time: Option<String>,

    /// 持续分钟数（当未传 `end_time` 时生效，默认 60）
    #[serde(default)]
    pub duration_minutes: Option<i64>,

    /// 事件详情/备注 (可选)
    #[serde(default)]
    pub description: Option<String>,

    /// 事件地点 (可选)
    #[serde(default)]
    pub location: Option<String>,

    /// 是否全天事件 (默认 false)
    #[serde(default)]
    pub all_day: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ICloudListEventsRequest {
    /// 可选日历名称；不填时默认查询“家庭 / Family”共享日历
    #[serde(default)]
    pub calendar_name: Option<String>,

    /// 查询起始时间 (可选，默认当前时间)
    #[serde(default)]
    pub start_time: Option<String>,

    /// 查询结束时间 (可选，默认起始时间往后 `days` 天)
    #[serde(default)]
    pub end_time: Option<String>,

    /// 当未指定 `end_time` 时向后查询的天数 (默认 7 天，最大 365 天)
    #[serde(default)]
    pub days: Option<i64>,
}

impl MyMeshServer {
    fn build_icloud_caldav_client(&self) -> Result<CalDavClient, String> {
        let creds = self.config.icloud.credentials()?;
        CalDavClient::new(creds)
            .map_err(|e| format!("Failed to initialize iCloud CalDAV client: {e}"))
    }
}

#[tool_router(router = icloud_tool_router, vis = "pub(crate)")]
impl MyMeshServer {
    #[tool(
        description = "连接 Apple iCloud 日历，自动查找“家庭”(Family / 家庭) 共享日历并添加日程事件。",
        annotations(
            title = "iCloud: 添加家庭共享日历事件",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn icloud_add_family_event(
        &self,
        Parameters(req): Parameters<ICloudAddFamilyEventRequest>,
    ) -> Result<CallToolResult, McpError> {
        let client = match self.build_icloud_caldav_client() {
            Ok(c) => c,
            Err(msg) => return Ok(CallToolResult::error(vec![ContentBlock::text(msg)])),
        };

        let (start, end) = match resolve_event_times(
            &req.start_time,
            req.end_time.as_deref(),
            req.duration_minutes,
            req.all_day,
            self.config.default_timezone,
        ) {
            Ok(pair) => pair,
            Err(e) => return Ok(CallToolResult::error(vec![ContentBlock::text(e.to_string())])),
        };

        let family_cal = match client
            .find_family_calendar(self.config.icloud.family_calendar.as_deref())
            .await
        {
            Ok(cal) => cal,
            Err(e) => return Ok(CallToolResult::error(vec![ContentBlock::text(e.to_string())])),
        };

        let new_event = NewCalendarEvent {
            summary: req.summary,
            start,
            end,
            description: req.description,
            location: req.location,
        };

        match client.create_event(&family_cal, &new_event).await {
            Ok(created) => {
                let json = serde_json::to_string_pretty(&created)
                    .unwrap_or_else(|_| format!("{created:?}"));
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "事件已成功添加到 iCloud 家庭日历 `{}`！\n{}",
                    created.calendar_name, json
                ))]))
            }
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "创建 iCloud 家庭日历事件失败: {e}"
            ))])),
        }
    }

    #[tool(
        description = "列出当前 Apple iCloud 账户下所有可用的日程日历及其名称、颜色与家庭共享标识。",
        annotations(
            title = "iCloud: 列出所有日历",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn icloud_list_calendars(&self) -> Result<CallToolResult, McpError> {
        let client = match self.build_icloud_caldav_client() {
            Ok(c) => c,
            Err(msg) => return Ok(CallToolResult::error(vec![ContentBlock::text(msg)])),
        };

        match client
            .list_calendars(self.config.icloud.family_calendar.as_deref())
            .await
        {
            Ok(calendars) => {
                let json = serde_json::to_string_pretty(&calendars)
                    .unwrap_or_else(|_| format!("{calendars:?}"));
                Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
            }
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "获取 iCloud 日历列表失败: {e}"
            ))])),
        }
    }

    #[tool(
        description = "向指定名称的 Apple iCloud 日历添加新事件（支持任意日历名称匹配）。",
        annotations(
            title = "iCloud: 添加指定日历事件",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn icloud_add_calendar_event(
        &self,
        Parameters(req): Parameters<ICloudAddCalendarEventRequest>,
    ) -> Result<CallToolResult, McpError> {
        let client = match self.build_icloud_caldav_client() {
            Ok(c) => c,
            Err(msg) => return Ok(CallToolResult::error(vec![ContentBlock::text(msg)])),
        };

        let (start, end) = match resolve_event_times(
            &req.start_time,
            req.end_time.as_deref(),
            req.duration_minutes,
            req.all_day,
            self.config.default_timezone,
        ) {
            Ok(pair) => pair,
            Err(e) => return Ok(CallToolResult::error(vec![ContentBlock::text(e.to_string())])),
        };

        let target_cal = match client
            .find_calendar_by_name(
                &req.calendar_name,
                self.config.icloud.family_calendar.as_deref(),
            )
            .await
        {
            Ok(cal) => cal,
            Err(e) => return Ok(CallToolResult::error(vec![ContentBlock::text(e.to_string())])),
        };

        let new_event = NewCalendarEvent {
            summary: req.summary,
            start,
            end,
            description: req.description,
            location: req.location,
        };

        match client.create_event(&target_cal, &new_event).await {
            Ok(created) => {
                let json = serde_json::to_string_pretty(&created)
                    .unwrap_or_else(|_| format!("{created:?}"));
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "事件已成功添加到 iCloud 日历 `{}`！\n{}",
                    created.calendar_name, json
                ))]))
            }
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "创建 iCloud 日历事件失败: {e}"
            ))])),
        }
    }

    #[tool(
        description = "查询 Apple iCloud 家庭共享日历（或指定日历）在给定时间范围内的日程事件。",
        annotations(
            title = "iCloud: 查询日历事件",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn icloud_list_calendar_events(
        &self,
        Parameters(req): Parameters<ICloudListEventsRequest>,
    ) -> Result<CallToolResult, McpError> {
        let client = match self.build_icloud_caldav_client() {
            Ok(c) => c,
            Err(msg) => return Ok(CallToolResult::error(vec![ContentBlock::text(msg)])),
        };

        let start = match req
            .start_time
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(s) => match parse_datetime_to_utc(s, self.config.default_timezone) {
                Ok(dt) => dt,
                Err(e) => return Ok(CallToolResult::error(vec![ContentBlock::text(e.to_string())])),
            },
            None => Utc::now(),
        };

        let days = req.days.unwrap_or(7).clamp(1, 365);
        let end = match req
            .end_time
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(s) => match parse_datetime_to_utc(s, self.config.default_timezone) {
                Ok(dt) => dt,
                Err(e) => return Ok(CallToolResult::error(vec![ContentBlock::text(e.to_string())])),
            },
            None => start + Duration::days(days),
        };

        if end <= start {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "`end_time` must be later than `start_time`",
            )]));
        }

        let target_cal = match req
            .calendar_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(name) => {
                client
                    .find_calendar_by_name(name, self.config.icloud.family_calendar.as_deref())
                    .await
            }
            None => {
                client
                    .find_family_calendar(self.config.icloud.family_calendar.as_deref())
                    .await
            }
        };

        let cal = match target_cal {
            Ok(c) => c,
            Err(e) => return Ok(CallToolResult::error(vec![ContentBlock::text(e.to_string())])),
        };

        match client.query_events(&cal, start, end).await {
            Ok(events) => {
                let payload = serde_json::json!({
                    "calendar": cal.display_name,
                    "range_start_utc": start.to_rfc3339(),
                    "range_end_utc": end.to_rfc3339(),
                    "count": events.len(),
                    "events": events,
                });
                let json = serde_json::to_string_pretty(&payload)
                    .unwrap_or_else(|_| payload.to_string());
                Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
            }
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "查询 iCloud 日历事件失败: {e}"
            ))])),
        }
    }
}
