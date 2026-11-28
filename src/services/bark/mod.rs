pub mod client;
pub mod tools;

use crate::config::{BarkConfig, ServiceStatusReport};

pub const BARK_TOOLS: &[&str] = &["bark_push_message"];

pub fn status_report(config: &BarkConfig) -> ServiceStatusReport {
    ServiceStatusReport {
        service: "bark",
        display_name: "Apple iPhone Push (Bark / APNs)",
        enabled: config.is_configured(),
        tools: if config.is_configured() {
            BARK_TOOLS.to_vec()
        } else {
            vec![]
        },
        config_hint: "Set `BARK_DEVICE_KEY` (or `bark.device_key` in `MYMESH_CONFIG_JSON`)",
    }
}
