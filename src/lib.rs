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
mod control;
mod daemon;
mod export;
mod gitflow;
#[cfg(feature = "gui")]
pub mod gui;
mod home;
mod hooks;
mod inputs;
mod limits;
mod maintain;
mod markdown;
mod mcp;
mod meter;
mod modelmetadata;
mod models;
mod net;
pub mod platform;
mod power;
mod pricing;
mod proc;
mod progress;
mod providers;
mod pyjson;
mod questions;
mod safepath;
mod server;
mod session;
mod sessions;
mod settings;
mod shellenv;
mod skills;
mod snapshots;
mod stats;
mod style;
mod suggestions;
mod terminals;
mod tracecmd;
mod tui;
mod updates;
mod usercommands;
mod workbench;
