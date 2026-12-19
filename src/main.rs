#![recursion_limit = "256"]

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
mod cli;
mod cliargs;
mod compaction;
mod config;
mod connections;
mod daemon;
mod export;
mod gitflow;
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
mod platform;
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

fn main() {
    // Before anything else: a process started with a cleared environment cannot open a socket on Windows
    // until `SystemRoot` is back, and `login` has to listen for the sign-in callback.
    platform::prepare_process();
    std::process::exit(cli::main(std::env::args().skip(1).collect()));
}
