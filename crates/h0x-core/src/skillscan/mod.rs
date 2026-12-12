//! Static checks on agent skills and MCP configs. Pure Rust, no network, nothing is run.

pub mod cache;
pub mod checks;
pub mod mcp;
pub mod scanners;

/// How bad a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Low,
    Medium,
    High,
    Critical,
}

/// One thing a check found. `file` is relative to the scanned folder (`/` separators), `.` for the folder itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub id: &'static str,
    pub severity: Severity,
    pub title: String,
    pub file: String,
    pub line: Option<u32>,
}
