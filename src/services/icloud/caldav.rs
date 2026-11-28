use crate::config::ICloudCredentials;
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use std::time::Duration as StdDuration;
use thiserror::Error;
use url::Url;
use uuid::Uuid;

const DAV_NS: &str = "DAV:";
const CALDAV_NS: &str = "urn:ietf:params:xml:ns:caldav";
const APPLE_ICAL_NS: &str = "http://apple.com/ns/ical/";
const MAX_WEBDAV_REDIRECTS: usize = 8;

#[derive(Debug, Error)]
pub enum CalDavError {
    #[error("Invalid CalDAV URL `{0}`: {1}")]
    InvalidUrl(String, String),

    #[error("HTTP transport error: {0}")]
    Transport(#[from] reqwest::Error),

    #[error("CalDAV server returned HTTP {status} at {url}: {body}")]
    HttpStatus {
        status: StatusCode,
        url: String,
        body: String,
    },

    #[error("Failed to parse WebDAV XML response: {0}")]
    XmlParse(#[from] roxmltree::Error),

    #[error("CalDAV discovery error: {0}")]
    Discovery(String),

    #[error("{0}")]
    CalendarNotFound(String),

    #[error("Invalid event time: {0}")]
    InvalidDateTime(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalendarInfo {
    pub display_name: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub is_family_calendar: bool,
}

#[derive(Debug, Clone)]
pub struct NewCalendarEvent {
    pub summary: String,
    pub start: EventTime,
    pub end: EventTime,
    pub description: Option<String>,
    pub location: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventTime {
    TimedUtc(DateTime<Utc>),
    AllDay(NaiveDate),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreatedEventInfo {
    pub uid: String,
    pub calendar_name: String,
    pub event_url: String,
    pub summary: String,
    pub start: String,
    pub end: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalendarEventSummary {
    pub uid: Option<String>,
    pub summary: Option<String>,
    pub dtstart: Option<String>,
    pub dtend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub href: String,
}

#[derive(Clone)]
pub struct CalDavClient {
    http: reqwest::Client,
    creds: ICloudCredentials,
}

impl CalDavClient {
    pub fn new(creds: ICloudCredentials) -> Result<Self, CalDavError> {
        // Disable automatic redirects so WebDAV methods (PROPFIND/REPORT/PUT) and
        // Basic Auth headers are preserved across iCloud pod redirects (e.g.
        // caldav.icloud.com -> pXX-caldav.icloud.com).
        let is_loopback = Url::parse(&creds.caldav_url).ok().is_some_and(|u| {
            matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "::1"))
        });
        let mut builder = reqwest::Client::builder()
            .redirect(Policy::none())
            .timeout(StdDuration::from_secs(30))
            .connect_timeout(StdDuration::from_secs(10))
            .user_agent(concat!("mymesh-mcp/", env!("CARGO_PKG_VERSION")));
        if is_loopback {
            builder = builder.no_proxy();
        }
        let http = builder.build()?;

        Ok(Self { http, creds })
    }

    async fn send_webdav(
        &self,
        method: Method,
        initial_url: &Url,
        headers: HeaderMap,
        body: Option<String>,
    ) -> Result<(StatusCode, Url, String), CalDavError> {
        let mut current_url = initial_url.clone();

        for _ in 0..=MAX_WEBDAV_REDIRECTS {
            let mut req = self
                .http
                .request(method.clone(), current_url.clone())
                .headers(headers.clone());

            let allow_auth = current_url.scheme() == "https"
                || matches!(
                    current_url.host_str(),
                    Some("localhost" | "127.0.0.1" | "::1")
                );
            if allow_auth {
                req = req.basic_auth(&self.creds.username, Some(&self.creds.password));
            }

            if let Some(ref payload) = body {
                req = req.body(payload.clone());
            }

            let resp = req.send().await?;
            let status = resp.status();

            if status.is_redirection()
                && let Some(loc) = resp.headers().get(http::header::LOCATION)
                && let Ok(loc_str) = loc.to_str()
            {
                current_url = current_url.join(loc_str).map_err(|e| {
                    CalDavError::InvalidUrl(loc_str.to_string(), e.to_string())
                })?;
                continue;
            }

            let text = resp.text().await?;
            return Ok((status, current_url, text));
        }

        Err(CalDavError::Discovery(format!(
            "Exceeded maximum redirects ({MAX_WEBDAV_REDIRECTS}) starting from {initial_url}"
        )))
    }

    async fn propfind(
        &self,
        url: &Url,
        depth: &str,
        xml_body: &str,
    ) -> Result<(Url, String), CalDavError> {
        let method = Method::from_bytes(b"PROPFIND").expect("valid PROPFIND method");
        let mut headers = HeaderMap::new();
        headers.insert("Depth", HeaderValue::from_str(depth).expect("valid Depth"));
        headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/xml; charset=utf-8"),
        );

        let (status, final_url, text) = self
            .send_webdav(method, url, headers, Some(xml_body.to_string()))
            .await?;

        if status != StatusCode::MULTI_STATUS && !status.is_success() {
            return Err(CalDavError::HttpStatus {
                status,
                url: final_url.to_string(),
                body: truncate_body(&text, 500),
            });
        }

        Ok((final_url, text))
    }

    pub async fn discover_calendar_home(&self) -> Result<Url, CalDavError> {
        let base_url = Url::parse(&self.creds.caldav_url)
            .map_err(|e| CalDavError::InvalidUrl(self.creds.caldav_url.clone(), e.to_string()))?;

        let discovery_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop>
    <d:current-user-principal/>
    <c:calendar-home-set/>
  </d:prop>
</d:propfind>"#;

        let (resolved_base, xml) = match self.propfind(&base_url, "0", discovery_xml).await {
            Ok(res) => res,
            Err(_) => {
                let well_known = base_url.join("/.well-known/caldav").map_err(|e| {
                    CalDavError::InvalidUrl("/.well-known/caldav".into(), e.to_string())
                })?;
                self.propfind(&well_known, "0", discovery_xml).await?
            }
        };

        if let Some(home_href) = extract_nested_href(&xml, CALDAV_NS, "calendar-home-set")? {
            return ensure_trailing_slash(
                resolved_base
                    .join(&home_href)
                    .map_err(|e| CalDavError::InvalidUrl(home_href, e.to_string()))?,
            );
        }

        let principal_href = extract_nested_href(&xml, DAV_NS, "current-user-principal")?
            .ok_or_else(|| {
                CalDavError::Discovery(
                    "CalDAV response did not include `current-user-principal` or `calendar-home-set`"
                        .to_string(),
                )
            })?;

        let principal_url = resolved_base
            .join(&principal_href)
            .map_err(|e| CalDavError::InvalidUrl(principal_href, e.to_string()))?;

        let home_propfind_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop>
    <c:calendar-home-set/>
  </d:prop>
</d:propfind>"#;

        let (resolved_principal, home_xml) =
            self.propfind(&principal_url, "0", home_propfind_xml).await?;

        let home_href = extract_nested_href(&home_xml, CALDAV_NS, "calendar-home-set")?
            .ok_or_else(|| {
                CalDavError::Discovery(
                    "Principal PROPFIND response did not include `calendar-home-set`".to_string(),
                )
            })?;

        let home_url = resolved_principal
            .join(&home_href)
            .map_err(|e| CalDavError::InvalidUrl(home_href, e.to_string()))?;

        ensure_trailing_slash(home_url)
    }

    pub async fn list_calendars(
        &self,
        family_keyword: Option<&str>,
    ) -> Result<Vec<CalendarInfo>, CalDavError> {
        let home_url = self.discover_calendar_home().await?;

        let list_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:ical="http://apple.com/ns/ical/">
  <d:prop>
    <d:displayname/>
    <d:resourcetype/>
    <c:supported-calendar-component-set/>
    <ical:calendar-color/>
  </d:prop>
</d:propfind>"#;

        let (resolved_home, response_xml) = self.propfind(&home_url, "1", list_xml).await?;
        parse_calendars_multistatus(&resolved_home, &response_xml, family_keyword)
    }

    pub async fn find_family_calendar(
        &self,
        family_keyword: Option<&str>,
    ) -> Result<CalendarInfo, CalDavError> {
        let calendars = self.list_calendars(family_keyword).await?;
        select_family_calendar(&calendars, family_keyword)
    }

    pub async fn find_calendar_by_name(
        &self,
        target_name: &str,
        family_keyword: Option<&str>,
    ) -> Result<CalendarInfo, CalDavError> {
        let calendars = self.list_calendars(family_keyword).await?;
        select_calendar_by_name(&calendars, target_name)
    }

    pub async fn create_event(
        &self,
        calendar: &CalendarInfo,
        event: &NewCalendarEvent,
    ) -> Result<CreatedEventInfo, CalDavError> {
        let uid = Uuid::new_v4().to_string();
        let ics_body = build_ics_payload(&uid, Utc::now(), event);

        let calendar_base = ensure_trailing_slash(
            Url::parse(&calendar.url)
                .map_err(|e| CalDavError::InvalidUrl(calendar.url.clone(), e.to_string()))?,
        )?;
        let resource_name = format!("{uid}.ics");
        let event_url = calendar_base
            .join(&resource_name)
            .map_err(|e| CalDavError::InvalidUrl(resource_name, e.to_string()))?;

        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("text/calendar; charset=utf-8"),
        );
        headers.insert(http::header::IF_NONE_MATCH, HeaderValue::from_static("*"));

        let (status, final_url, resp_body) = self
            .send_webdav(Method::PUT, &event_url, headers, Some(ics_body))
            .await?;

        if !status.is_success() {
            return Err(CalDavError::HttpStatus {
                status,
                url: final_url.to_string(),
                body: truncate_body(&resp_body, 500),
            });
        }

        Ok(CreatedEventInfo {
            uid,
            calendar_name: calendar.display_name.clone(),
            event_url: final_url.to_string(),
            summary: event.summary.clone(),
            start: event.start.display_iso(),
            end: event.end.display_iso(),
            location: event.location.clone(),
            description: event.description.clone(),
        })
    }

    pub async fn query_events(
        &self,
        calendar: &CalendarInfo,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<CalendarEventSummary>, CalDavError> {
        let calendar_url = Url::parse(&calendar.url)
            .map_err(|e| CalDavError::InvalidUrl(calendar.url.clone(), e.to_string()))?;

        let start_str = start.format("%Y%m%dT%H%M%SZ");
        let end_str = end.format("%Y%m%dT%H%M%SZ");

        let report_xml = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop>
    <d:getetag/>
    <c:calendar-data/>
  </d:prop>
  <c:filter>
    <c:comp-filter name="VCALENDAR">
      <c:comp-filter name="VEVENT">
        <c:time-range start="{start_str}" end="{end_str}"/>
      </c:comp-filter>
    </c:comp-filter>
  </c:filter>
</c:calendar-query>"#
        );

        let method = Method::from_bytes(b"REPORT").expect("valid REPORT method");
        let mut headers = HeaderMap::new();
        headers.insert("Depth", HeaderValue::from_static("1"));
        headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/xml; charset=utf-8"),
        );

        let (status, final_url, body) = self
            .send_webdav(method, &calendar_url, headers, Some(report_xml))
            .await?;

        if status != StatusCode::MULTI_STATUS && !status.is_success() {
            return Err(CalDavError::HttpStatus {
                status,
                url: final_url.to_string(),
                body: truncate_body(&body, 500),
            });
        }

        parse_calendar_events_multistatus(&final_url, &body)
    }
}

impl EventTime {
    pub fn display_iso(&self) -> String {
        match self {
            EventTime::TimedUtc(dt) => dt.to_rfc3339(),
            EventTime::AllDay(date) => date.format("%Y-%m-%d").to_string(),
        }
    }
}

pub fn resolve_event_times(
    start_raw: &str,
    end_raw: Option<&str>,
    duration_minutes: Option<i64>,
    force_all_day: bool,
    default_tz: Tz,
) -> Result<(EventTime, EventTime), CalDavError> {
    let start_trimmed = start_raw.trim();
    if start_trimmed.is_empty() {
        return Err(CalDavError::InvalidDateTime(
            "`start_time` must not be empty".to_string(),
        ));
    }

    let duration_mins = duration_minutes.unwrap_or(60);
    if duration_mins <= 0 {
        return Err(CalDavError::InvalidDateTime(
            "`duration_minutes` must be greater than 0".to_string(),
        ));
    }

    if force_all_day {
        let start_date = parse_date_prefix(start_trimmed, default_tz)?;
        let end_date = if let Some(end_str) = end_raw.map(str::trim).filter(|s| !s.is_empty()) {
            let parsed_end = parse_date_prefix(end_str, default_tz)?;
            if parsed_end <= start_date {
                start_date + Duration::days(1)
            } else {
                parsed_end
            }
        } else {
            start_date + Duration::days(1)
        };
        return Ok((EventTime::AllDay(start_date), EventTime::AllDay(end_date)));
    }

    if let Ok(start_date) = NaiveDate::parse_from_str(start_trimmed, "%Y-%m-%d") {
        let end_date = if let Some(end_str) = end_raw.map(str::trim).filter(|s| !s.is_empty()) {
            let parsed_end = NaiveDate::parse_from_str(end_str, "%Y-%m-%d").map_err(|_| {
                CalDavError::InvalidDateTime(format!(
                    "`start_time` ({start_trimmed}) is an all-day date (YYYY-MM-DD), so `end_time` ({end_str}) must also be YYYY-MM-DD"
                ))
            })?;
            if parsed_end <= start_date {
                start_date + Duration::days(1)
            } else {
                parsed_end
            }
        } else {
            start_date + Duration::days(1)
        };
        return Ok((EventTime::AllDay(start_date), EventTime::AllDay(end_date)));
    }

    let start_utc = parse_datetime_to_utc(start_trimmed, default_tz)?;
    let end_utc = if let Some(end_str) = end_raw.map(str::trim).filter(|s| !s.is_empty()) {
        let parsed_end = parse_datetime_to_utc(end_str, default_tz)?;
        if parsed_end <= start_utc {
            return Err(CalDavError::InvalidDateTime(format!(
                "`end_time` ({parsed_end}) must be later than `start_time` ({start_utc})"
            )));
        }
        parsed_end
    } else {
        start_utc + Duration::minutes(duration_mins)
    };

    Ok((EventTime::TimedUtc(start_utc), EventTime::TimedUtc(end_utc)))
}

pub fn parse_datetime_to_utc(raw: &str, default_tz: Tz) -> Result<DateTime<Utc>, CalDavError> {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.with_timezone(&Utc));
    }

    const NAIVE_FORMATS: &[&str] = &[
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ];

    for fmt in NAIVE_FORMATS {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            let localized = default_tz
                .from_local_datetime(&naive)
                .earliest()
                .ok_or_else(|| {
                    CalDavError::InvalidDateTime(format!(
                        "Datetime `{trimmed}` does not exist in timezone `{default_tz}`"
                    ))
                })?;
            return Ok(localized.with_timezone(&Utc));
        }
    }

    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        && let Some(naive) = date.and_hms_opt(0, 0, 0)
        && let Some(localized) = default_tz.from_local_datetime(&naive).earliest()
    {
        return Ok(localized.with_timezone(&Utc));
    }

    Err(CalDavError::InvalidDateTime(format!(
        "Cannot parse `{trimmed}`. Expected ISO-8601 / RFC3339 (e.g. `2026-11-28T18:00:00+08:00`), local time (`2026-11-28 18:00`), or date (`2026-11-28`)."
    )))
}

fn parse_date_prefix(raw: &str, default_tz: Tz) -> Result<NaiveDate, CalDavError> {
    if let Ok(d) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return Ok(d);
    }
    let dt = parse_datetime_to_utc(raw, default_tz)?;
    Ok(dt.with_timezone(&default_tz).date_naive())
}

pub fn is_family_calendar_name(display_name: &str, custom_keyword: Option<&str>) -> bool {
    if let Some(kw) = custom_keyword.map(str::trim).filter(|s| !s.is_empty()) {
        return display_name.to_lowercase().contains(&kw.to_lowercase());
    }
    display_name.to_lowercase().contains("family") || display_name.contains("家庭")
}

pub fn select_family_calendar(
    calendars: &[CalendarInfo],
    custom_keyword: Option<&str>,
) -> Result<CalendarInfo, CalDavError> {
    if let Some(kw) = custom_keyword.map(str::trim).filter(|s| !s.is_empty()) {
        let kw_lower = kw.to_lowercase();
        if let Some(exact) = calendars
            .iter()
            .find(|c| c.display_name.to_lowercase() == kw_lower)
        {
            return Ok(exact.clone());
        }
        if let Some(sub) = calendars
            .iter()
            .find(|c| c.display_name.to_lowercase().contains(&kw_lower))
        {
            return Ok(sub.clone());
        }
    } else {
        if let Some(exact) = calendars.iter().find(|c| {
            c.display_name.eq_ignore_ascii_case("family") || c.display_name.trim() == "家庭"
        }) {
            return Ok(exact.clone());
        }
        if let Some(sub) = calendars.iter().find(|c| c.is_family_calendar) {
            return Ok(sub.clone());
        }
    }

    let available = calendars
        .iter()
        .map(|c| format!("\"{}\"", c.display_name))
        .collect::<Vec<_>>()
        .join(", ");

    Err(CalDavError::CalendarNotFound(format!(
        "未找到家庭共享日历（匹配规则: {}）。当前账户可用日历: [{}]",
        custom_keyword.unwrap_or("Family / 家庭"),
        available
    )))
}

pub fn select_calendar_by_name(
    calendars: &[CalendarInfo],
    target_name: &str,
) -> Result<CalendarInfo, CalDavError> {
    let needle = target_name.trim().to_lowercase();
    if let Some(exact) = calendars
        .iter()
        .find(|c| c.display_name.trim().to_lowercase() == needle)
    {
        return Ok(exact.clone());
    }
    if let Some(sub) = calendars
        .iter()
        .find(|c| c.display_name.to_lowercase().contains(&needle))
    {
        return Ok(sub.clone());
    }

    let available = calendars
        .iter()
        .map(|c| format!("\"{}\"", c.display_name))
        .collect::<Vec<_>>()
        .join(", ");

    Err(CalDavError::CalendarNotFound(format!(
        "未找到名称匹配 `{target_name}` 的日历。当前账户可用日历: [{available}]"
    )))
}

pub fn build_ics_payload(
    uid: &str,
    dtstamp: DateTime<Utc>,
    event: &NewCalendarEvent,
) -> String {
    let mut lines = Vec::with_capacity(14);
    lines.push("BEGIN:VCALENDAR".to_string());
    lines.push("VERSION:2.0".to_string());
    lines.push("PRODID:-//MyMesh MCP//iCloud CalDAV Connector//EN".to_string());
    lines.push("CALSCALE:GREGORIAN".to_string());
    lines.push("BEGIN:VEVENT".to_string());
    lines.push(format!("UID:{}", escape_ics_text(uid)));
    lines.push(format!("DTSTAMP:{}", dtstamp.format("%Y%m%dT%H%M%SZ")));

    match (&event.start, &event.end) {
        (EventTime::TimedUtc(start), EventTime::TimedUtc(end)) => {
            lines.push(format!("DTSTART:{}", start.format("%Y%m%dT%H%M%SZ")));
            lines.push(format!("DTEND:{}", end.format("%Y%m%dT%H%M%SZ")));
        }
        (EventTime::AllDay(start), EventTime::AllDay(end)) => {
            lines.push(format!("DTSTART;VALUE=DATE:{}", start.format("%Y%m%d")));
            lines.push(format!("DTEND;VALUE=DATE:{}", end.format("%Y%m%d")));
        }
        _ => unreachable!("start and end EventTime variants are always matched"),
    }

    lines.push(format!("SUMMARY:{}", escape_ics_text(&event.summary)));

    if let Some(desc) = event
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("DESCRIPTION:{}", escape_ics_text(desc)));
    }

    if let Some(loc) = event
        .location
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("LOCATION:{}", escape_ics_text(loc)));
    }

    lines.push("STATUS:CONFIRMED".to_string());
    lines.push("END:VEVENT".to_string());
    lines.push("END:VCALENDAR".to_string());

    let mut out = String::new();
    for line in lines {
        fold_ics_line(&line, &mut out);
    }
    out
}

fn escape_ics_text(input: &str) -> String {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out
}

fn fold_ics_line(line: &str, out: &mut String) {
    const MAX_OCTETS: usize = 75;
    if line.len() <= MAX_OCTETS {
        out.push_str(line);
        out.push_str("\r\n");
        return;
    }

    let mut first_line = true;
    let mut current_bytes = 0usize;

    for ch in line.chars() {
        let ch_len = ch.len_utf8();
        let limit = if first_line {
            MAX_OCTETS
        } else {
            MAX_OCTETS - 1
        };

        if current_bytes + ch_len > limit && current_bytes > 0 {
            out.push_str("\r\n ");
            first_line = false;
            current_bytes = 0;
        }

        out.push(ch);
        current_bytes += ch_len;
    }
    out.push_str("\r\n");
}

fn extract_nested_href(
    xml: &str,
    prop_ns: &str,
    prop_name: &str,
) -> Result<Option<String>, CalDavError> {
    let doc = roxmltree::Document::parse(xml)?;
    for node in doc.descendants() {
        if node.is_element()
            && node.tag_name().name() == prop_name
            && matches_ns(node, prop_ns)
        {
            for child in node.descendants() {
                if child.is_element()
                    && child.tag_name().name() == "href"
                    && matches_ns(child, DAV_NS)
                    && let Some(text) = child.text().map(str::trim).filter(|s| !s.is_empty())
                {
                    return Ok(Some(text.to_string()));
                }
            }
        }
    }
    Ok(None)
}

fn parse_calendars_multistatus(
    base_url: &Url,
    xml: &str,
    family_keyword: Option<&str>,
) -> Result<Vec<CalendarInfo>, CalDavError> {
    let doc = roxmltree::Document::parse(xml)?;
    let mut calendars = Vec::new();

    for response in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "response" && matches_ns(*n, DAV_NS))
    {
        let Some(href) = response
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "href" && matches_ns(*n, DAV_NS))
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let mut is_calendar = false;
        let mut is_excluded_special = false;
        let mut display_name: Option<String> = None;
        let mut color: Option<String> = None;
        let mut comp_names: Vec<String> = Vec::new();

        for propstat in response.children().filter(|n| {
            n.is_element() && n.tag_name().name() == "propstat" && matches_ns(*n, DAV_NS)
        }) {
            let status_ok = propstat
                .children()
                .find(|n| {
                    n.is_element() && n.tag_name().name() == "status" && matches_ns(*n, DAV_NS)
                })
                .and_then(|n| n.text())
                .is_none_or(|s| s.contains(" 200 "));

            if !status_ok {
                continue;
            }

            let Some(prop) = propstat.children().find(|n| {
                n.is_element() && n.tag_name().name() == "prop" && matches_ns(*n, DAV_NS)
            }) else {
                continue;
            };

            for item in prop.children().filter(|n| n.is_element()) {
                let name = item.tag_name().name();
                if name == "resourcetype" && matches_ns(item, DAV_NS) {
                    for rt in item.children().filter(|n| n.is_element()) {
                        let rt_name = rt.tag_name().name();
                        if rt_name == "calendar" && matches_ns(rt, CALDAV_NS) {
                            is_calendar = true;
                        }
                        if matches!(
                            rt_name,
                            "schedule-inbox"
                                | "schedule-outbox"
                                | "notification"
                                | "dropbox-home"
                                | "deleted-calendar"
                        ) {
                            is_excluded_special = true;
                        }
                    }
                } else if name == "displayname" && matches_ns(item, DAV_NS) {
                    if let Some(t) = item.text().map(str::trim).filter(|s| !s.is_empty()) {
                        display_name = Some(t.to_string());
                    }
                } else if name == "calendar-color" && matches_ns(item, APPLE_ICAL_NS) {
                    if let Some(t) = item.text().map(str::trim).filter(|s| !s.is_empty()) {
                        color = Some(t.to_string());
                    }
                } else if name == "supported-calendar-component-set"
                    && matches_ns(item, CALDAV_NS)
                {
                    for comp in item.children().filter(|n| {
                        n.is_element() && n.tag_name().name() == "comp" && matches_ns(*n, CALDAV_NS)
                    }) {
                        if let Some(comp_name) = comp.attribute("name") {
                            comp_names.push(comp_name.to_ascii_uppercase());
                        }
                    }
                }
            }
        }

        if !is_calendar || is_excluded_special {
            continue;
        }

        if !comp_names.is_empty() && !comp_names.iter().any(|c| c == "VEVENT") {
            continue;
        }

        let resolved_url = ensure_trailing_slash(
            base_url
                .join(href)
                .map_err(|e| CalDavError::InvalidUrl(href.to_string(), e.to_string()))?,
        )?;

        let fallback_name = resolved_url
            .path_segments()
            .and_then(|mut segs| segs.rfind(|s| !s.is_empty()))
            .unwrap_or("Unnamed")
            .to_string();

        let final_name = display_name.unwrap_or(fallback_name);
        let is_family_calendar = is_family_calendar_name(&final_name, family_keyword);

        calendars.push(CalendarInfo {
            display_name: final_name,
            url: resolved_url.to_string(),
            color,
            is_family_calendar,
        });
    }

    Ok(calendars)
}

fn parse_calendar_events_multistatus(
    base_url: &Url,
    xml: &str,
) -> Result<Vec<CalendarEventSummary>, CalDavError> {
    let doc = roxmltree::Document::parse(xml)?;
    let mut events = Vec::new();

    for response in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "response" && matches_ns(*n, DAV_NS))
    {
        let href = response
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "href" && matches_ns(*n, DAV_NS))
            .and_then(|n| n.text())
            .map(str::trim)
            .unwrap_or_default();

        let resolved_href = base_url
            .join(href)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| href.to_string());

        for cal_data in response.descendants().filter(|n| {
            n.is_element() && n.tag_name().name() == "calendar-data" && matches_ns(*n, CALDAV_NS)
        }) {
            if let Some(ics_raw) = cal_data.text() {
                events.extend(parse_vevents_from_ics(ics_raw, &resolved_href));
            }
        }
    }

    Ok(events)
}

fn parse_vevents_from_ics(ics_raw: &str, href: &str) -> Vec<CalendarEventSummary> {
    let unfolded = ics_raw
        .replace("\r\n ", "")
        .replace("\r\n\t", "")
        .replace("\n ", "")
        .replace("\n\t", "");

    let mut results = Vec::new();
    let mut in_vevent = false;
    let mut current: Option<CalendarEventSummary> = None;

    for raw_line in unfolded.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.eq_ignore_ascii_case("BEGIN:VEVENT") {
            in_vevent = true;
            current = Some(CalendarEventSummary {
                uid: None,
                summary: None,
                dtstart: None,
                dtend: None,
                location: None,
                description: None,
                href: href.to_string(),
            });
            continue;
        }
        if line.eq_ignore_ascii_case("END:VEVENT") {
            in_vevent = false;
            if let Some(ev) = current.take() {
                results.push(ev);
            }
            continue;
        }
        if !in_vevent {
            continue;
        }

        if let Some((prop_part, val_part)) = line.split_once(':')
            && let Some(ref mut ev) = current
        {
            let prop_name = prop_part
                .split(';')
                .next()
                .unwrap_or(prop_part)
                .to_ascii_uppercase();
            let unescaped = unescape_ics_text(val_part);
            match prop_name.as_str() {
                "UID" => ev.uid = Some(unescaped),
                "SUMMARY" => ev.summary = Some(unescaped),
                "DTSTART" => ev.dtstart = Some(unescaped),
                "DTEND" => ev.dtend = Some(unescaped),
                "LOCATION" if !unescaped.is_empty() => ev.location = Some(unescaped),
                "DESCRIPTION" if !unescaped.is_empty() => ev.description = Some(unescaped),
                _ => {}
            }
        }
    }

    results
}

fn unescape_ics_text(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    let mut chars = val.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some('\\') => out.push('\\'),
                Some(';') => out.push(';'),
                Some(',') => out.push(','),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn matches_ns(node: roxmltree::Node<'_, '_>, expected_ns: &str) -> bool {
    match node.tag_name().namespace() {
        Some(ns) => ns.eq_ignore_ascii_case(expected_ns),
        None => false,
    }
}

fn ensure_trailing_slash(mut url: Url) -> Result<Url, CalDavError> {
    if !url.path().ends_with('/') {
        let new_path = format!("{}/", url.path());
        url.set_path(&new_path);
    }
    Ok(url)
}

fn truncate_body(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let prefix: String = s.chars().take(max_chars).collect();
        format!("{prefix}...")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ics_utf8_line_folding_preserves_chinese_characters() {
        let dtstamp = DateTime::parse_from_rfc3339("2026-11-27T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let start = DateTime::parse_from_rfc3339("2026-11-28T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let end = start + Duration::hours(1);

        let event = NewCalendarEvent {
            summary: "家庭聚餐 (API 测试) — 这是一个非常长的中文标题用于验证按75字节折叠时不会截断多字节UTF-8字符".to_string(),
            start: EventTime::TimedUtc(start),
            end: EventTime::TimedUtc(end),
            description: Some("第一行备注\n第二行包含逗号,分号;以及反斜杠\\".to_string()),
            location: Some("家里".to_string()),
        };

        let ics = build_ics_payload("test-uid-123", dtstamp, &event);
        for raw_line in ics.split("\r\n") {
            assert!(
                raw_line.len() <= 75,
                "ICS line exceeded 75 octets ({} bytes): {raw_line}",
                raw_line.len()
            );
        }

        let parsed = parse_vevents_from_ics(&ics, "https://example.com/cal/test-uid-123.ics");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].summary.as_deref(), Some(event.summary.as_str()));
        assert_eq!(
            parsed[0].description.as_deref(),
            Some("第一行备注\n第二行包含逗号,分号;以及反斜杠\\")
        );
        assert_eq!(parsed[0].location.as_deref(), Some("家里"));
    }

    #[test]
    fn test_resolve_event_times_naive_shanghai_and_all_day() {
        let tz = chrono_tz::Asia::Shanghai;
        let (start, end) =
            resolve_event_times("2026-11-28 18:30", None, None, false, tz).unwrap();
        assert_eq!(
            start,
            EventTime::TimedUtc(
                DateTime::parse_from_rfc3339("2026-11-28T10:30:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );
        assert_eq!(
            end,
            EventTime::TimedUtc(
                DateTime::parse_from_rfc3339("2026-11-28T11:30:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );

        let (d_start, d_end) =
            resolve_event_times("2026-12-01", None, None, false, tz).unwrap();
        assert_eq!(
            d_start,
            EventTime::AllDay(NaiveDate::from_ymd_opt(2026, 12, 1).unwrap())
        );
        assert_eq!(
            d_end,
            EventTime::AllDay(NaiveDate::from_ymd_opt(2026, 12, 2).unwrap())
        );
    }
}
