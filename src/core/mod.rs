//! Building blocks shared across all RTK modules.

pub mod arg_tokenizer;
pub mod args_utils;
pub mod ask;
pub mod auto_update;
pub mod auto_update_cmd;
#[cfg(feature = "engine")]
pub mod call_context;
#[cfg(feature = "engine")]
pub mod classify;
pub mod config;
pub mod constants;
pub mod db;
#[cfg(feature = "engine")]
pub mod deps;
pub mod display_helpers;
pub mod file_access;
pub mod filter;
pub mod guard;
pub mod http;
pub mod invocation;
#[cfg(feature = "engine")]
pub mod pipeline_catalog;
#[cfg(feature = "engine")]
pub mod pipeline_cmd;
#[cfg(feature = "engine")]
pub mod pipeline_config;
#[cfg(not(feature = "engine"))]
#[path = "pipeline_config_oss.rs"]
pub mod pipeline_config;
#[cfg(feature = "engine")]
pub mod pipeline_log;
#[cfg(feature = "engine")]
pub mod pipeline_remote;
#[cfg(feature = "engine")]
pub mod plugins_cmd;
pub mod pro_hint;
#[cfg_attr(not(feature = "engine"), allow(dead_code))]
pub mod process;
#[cfg(feature = "engine")]
pub mod proxy_download;
pub mod retriever;
pub mod runner;
pub mod shell;
pub mod stream;
#[cfg(feature = "engine")]
pub mod task_cmd;
pub mod tee;
pub mod tee_file;
pub mod telemetry;
pub mod telemetry_cmd;
#[cfg(test)]
pub mod test_isolation;
pub mod toml_filter;
pub mod tracking;
pub mod truncate;
pub mod user_dirs;
pub mod user_env;
pub mod utils;

#[cfg(windows)]
mod windows_path;
