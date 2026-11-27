pub mod caldav;
pub mod tools;

use crate::config::{ICloudConfig, ServiceStatusReport};

pub const ICLOUD_TOOLS: &[&str] = &[
    "icloud_add_family_event",
    "icloud_list_calendars",
    "icloud_add_calendar_event",
    "icloud_list_calendar_events",
];

pub fn status_report(config: &ICloudConfig) -> ServiceStatusReport {
    ServiceStatusReport {
        service: "icloud",
        display_name: "Apple iCloud (CalDAV Calendar)",
        enabled: config.is_configured(),
        tools: if config.is_configured() {
            ICLOUD_TOOLS.to_vec()
        } else {
            vec![]
        },
        config_hint: "Set `ICLOUD_USERNAME` + `ICLOUD_PASSWORD` (App-Specific Password) or `icloud` in `MYMESH_CONFIG_JSON`",
    }
}
