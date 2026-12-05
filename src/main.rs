//! logic-edit: self-reliant non-linear editor. No ffmpeg, no ffprobe.

mod audio;
mod cli;
mod journal;
mod grade;
mod json;
mod limits;
mod media;
mod project;
mod render;
mod transition;
mod util;

use json::Json;
use std::process::ExitCode;
use util::LogicError;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match cli::run(&args) {
        Ok(Some(value)) => {
            println!("{}", value.pretty());
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::SUCCESS,
        Err(e) => {
            emit_error(&e);
            if e.code == "E_USAGE" {
                ExitCode::from(2)
            } else {
                ExitCode::from(1)
            }
        }
    }
}

fn emit_error(e: &LogicError) {
    let mut err = Json::obj();
    err.set("code", Json::str(e.code));
    err.set("message", Json::str(e.message.clone()));
    let mut root = Json::obj();
    root.set("ok", Json::Bool(false));
    root.set("error", err);
    eprintln!("{}", root.stringify());
}
