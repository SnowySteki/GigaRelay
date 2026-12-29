#![windows_subsystem = "windows"]

mod archive;
mod runtime;
mod shell;
mod ui;
mod upload;

fn main() {
    if let Err(error) = runtime::run() {
        runtime::alert(&format!("{error:#}"));
    }
}
