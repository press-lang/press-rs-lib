//! Minimal example plugin: tag `hello`.
//!
//! Its functions cover every value kind the protocol carries, the host callback,
//! and the failure modes a host has to survive (error return, panic, crash,
//! hang). The press test suite installs the built binary through
//! `rho plugin install`.

use std::thread::sleep;
use std::time::Duration;

use press_plugin::{callback, cli, Call, PressPlugin, PressResult, Timeout, Value};

fn greet(call: &Call<'_>) -> PressResult {
    let name = call.str(0).unwrap_or("world");
    Ok(Value::from(format!("hello, {name}")))
}

fn add(call: &Call<'_>) -> PressResult {
    let a = call.require_number(0, "the first addend")?;
    let b = call.require_number(1, "the second addend")?;
    Ok(Value::Number(a + b))
}

fn negate(call: &Call<'_>) -> PressResult {
    Ok(Value::Bool(!call.boolean(0).unwrap_or(false)))
}

/// Echoes the first argument back unchanged, so a test can see what arrived.
fn echo(call: &Call<'_>) -> PressResult {
    Ok(call.args.first().cloned().unwrap_or(Value::Null))
}

/// Reports a Press error value rather than panicking.
fn boom(_call: &Call<'_>) -> PressResult {
    Err("boom from the plugin".into())
}

fn explode(_call: &Call<'_>) -> PressResult {
    panic!("explode panicked")
}

/// Kills the process without answering: the host must survive this.
fn crash(_call: &Call<'_>) -> PressResult {
    std::process::abort();
}

fn hang(_call: &Call<'_>) -> PressResult {
    sleep(Duration::from_secs(600));
    Ok(Value::Null)
}

/// Proves stderr stays a log channel and does not corrupt the frame stream.
fn talkative(call: &Call<'_>) -> PressResult {
    eprintln!("hello plugin logging to stderr: {:?}", call.args.first());
    Ok(Value::Number(42.0))
}

/// Calls the host's `view` function and returns what it produced.
fn view_through_host(_call: &Call<'_>) -> PressResult {
    callback("view")
}

/// Event loop shape: keeps calling back into the host until it answers "quit",
/// which is what a UI backend does once per frame. Declared with no timeout
/// because a window stays open as long as the program runs.
fn drive_view(_call: &Call<'_>) -> PressResult {
    let mut frames = 0.0;
    loop {
        let value = callback("view")?;
        frames += 1.0;
        if matches!(&value, Value::String(s) if s == "quit") || frames > 1000.0 {
            return Ok(Value::Number(frames));
        }
    }
}

pub fn plugin() -> PressPlugin {
    PressPlugin::new("hello", env!("CARGO_PKG_VERSION"))
        .executable("bin/hello-plugin")
        .function("greet", greet)
        .function("add", add)
        .function("negate", negate)
        .function("echo", echo)
        .function("boom", boom)
        .function("explode", explode)
        .function("crash", crash)
        .function("hang", hang)
        .function("talkative", talkative)
        .function("view_through_host", view_through_host)
        .function_with_timeout("drive_view", Timeout::None, drive_view)
}

fn main() -> std::io::Result<()> {
    cli(plugin)
}
