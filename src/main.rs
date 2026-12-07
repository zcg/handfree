#![recursion_limit = "256"]

mod account;
mod acp;
mod acp_mcp;
mod agent;
mod auth;
mod calltrace;
mod cancel;
mod checkcmd;
mod cli;
mod cliargs;
mod compaction;
mod config;
mod daemon;
mod export;
mod connections;
mod home;
mod hooks;
mod maintain;
mod gitflow;
mod limits;
mod modelmetadata;
mod proc;
mod snapshots;

mod markdown;
mod models;
mod mcp;
mod pricing;
mod platform;
mod progress;
mod providers;
mod pyjson;
mod session;
mod sessions;
mod settings;
mod shellenv;
mod skills;
mod stats;
mod tracecmd;
#[allow(dead_code)]
mod usercommands;
#[allow(dead_code)] // ported whole from FreeHand; some of it is reached only from what tokencode does not have yet
mod inputs;
#[allow(dead_code)]
mod meter;
#[allow(dead_code)]
mod style;
#[allow(dead_code)]
mod suggestions;
#[allow(dead_code)]
#[allow(dead_code)] // ported whole from FreeHand; some of it is reached only from what tokencode does not have yet
mod tui;
mod control;
mod server;
mod terminals;
mod workbench;

fn main() {
    // Before anything else: a process started with a cleared environment cannot open a socket on Windows
    // until `SystemRoot` is back, and `login` has to listen for the sign-in callback.
    platform::prepare_process();
    std::process::exit(cli::main(std::env::args().skip(1).collect()));
}
