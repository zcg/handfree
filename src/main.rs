//! The `handfree` command: a thin binary around the library's CLI entry point.
fn main() {
    // Before anything else: a process started with a cleared environment cannot open a socket on Windows
    // until `SystemRoot` is back, and `login` has to listen for the sign-in callback.
    handfree::platform::prepare_process();
    std::process::exit(handfree::cli::main(std::env::args().skip(1).collect()));
}
