use super::types::ConnectionMap;
use crate::local::LocalTwitch;

pub struct FrontendApi {
    pub host_info: HostInfo,
    pub connection_state: ConnectionMap,
    pub asset_path: String,
    /// The emulated Twitch that test events are sent through; only present in local mode.
    pub test_events: Option<LocalTwitch>,
}

#[derive(Clone)]
pub struct HostInfo {
    pub websocket_host: String,
    pub ws_port: u16,
    pub http_port: u16,
    pub http_host: String,
}

impl HostInfo {
    pub fn get_http_address(&self) -> String {
        format!("{}:{}", self.http_host, self.http_port)
    }

    pub fn get_ws_address(&self) -> String {
        format!("{}:{}", "0.0.0.0", self.ws_port)
    }
}
