//! `crawl`, the crawlapi command-line tool: every module the binary runs, public so the
//! integration tests drive them as the binary does.

pub mod account;
pub mod agent;
pub mod answer;
pub mod api;
pub mod app;
pub mod args;
pub mod auth;
pub mod batch;
pub mod billing;
pub mod codes;
pub mod config;
pub mod doctor;
pub mod engine;
pub mod fence;
pub mod files;
pub mod glob;
pub mod help;
pub mod journal;
pub mod keys;
pub mod mcp;
pub mod mcp_site;
pub mod output;
pub mod pace;
pub mod paths;
pub mod problem;
pub mod progress;
pub mod quota;
pub mod report;
pub mod scrape;
pub mod session;
pub mod setup;
pub mod site;
pub mod skill;
pub mod table;
pub mod tally;
pub mod upgrade;
pub mod usage;
pub mod wire;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
