#![recursion_limit = "256"]

// The handfree library: the agent runtime, sessions, interfaces and the API the optional desktop GUI uses.
// `main.rs` is a thin binary around `cli::main`, so the CLI stays one small binary and the GUI compiles only
// with `--features gui`.

mod account;
mod acp;
mod acp_mcp;
mod agent;
mod attachments;
mod auth;
mod calltrace;
mod cancel;
mod capabilities;
mod checkcmd;
pub mod cli;
mod cliargs;
mod compaction;
mod config;
mod connections;
mod daemon;
mod export;
mod gitflow;
#[cfg(feature = "gui")]
pub mod gui;
mod home;
mod hooks;
mod limits;
mod maintain;
mod modelmetadata;
mod proc;
mod snapshots;
mod control;
mod inputs;
mod markdown;
mod mcp;
mod meter;
mod models;
mod net;
pub mod platform;
mod power;
mod pricing;
mod progress;
mod providers;
mod pyjson;
mod safepath;
mod server;
mod session;
mod sessions;
mod settings;
mod shellenv;
mod skills;
mod stats;
mod style;
mod suggestions;
mod terminals;
mod tracecmd;
mod tui;
mod usercommands;
mod workbench;
