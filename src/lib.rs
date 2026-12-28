pub mod config;
pub mod db;
pub mod mcp;
mod mcp_files;
pub mod metrics;
pub mod runtime;
pub mod terminal;
mod terminal_keys;
pub mod tmux;
pub mod tui;
pub mod web;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod port_proxy;
pub mod processes;

pub mod query_proxy;

pub mod output_contracts;
pub mod terminal_filter;

pub mod image_tool;

pub mod subdomain_proxy;

pub mod audit;
pub mod workspace_files;
pub mod workspace_tools;

pub mod generic_proxy;

pub mod forward_proxy;

pub mod webterm_cmd;

pub mod shell_tool;

pub mod call_context;

pub mod output_preview;

pub mod autoboot;

pub mod desktop;

#[cfg(target_os = "linux")]
mod computer_use;
