//! Rust SDK for Press plugins.
//!
//! A plugin owns one tag and exports Press-callable functions. Its executable
//! speaks protocol version 1 (see `PROTOCOL.md`) on stdin and stdout:
//!
//! ```no_run
//! use press_plugin::{Call, PressPlugin, PressResult, Value};
//!
//! fn greet(call: &Call<'_>) -> PressResult {
//!     let name = call.str(0).unwrap_or("world");
//!     Ok(Value::from(format!("hello, {name}")))
//! }
//!
//! fn main() -> std::io::Result<()> {
//!     PressPlugin::new("hello", "0.1.0").function("greet", greet).serve()
//! }
//! ```
//!
//! stdout carries protocol frames, so plugin code must not write to it. Log to
//! stderr instead.
//!
//! Every plugin also declares the metadata rho installs from. Build the same
//! builder twice - once to serve, once to print the manifest - so the manifest
//! can never disagree with the binary:
//!
//! ```no_run
//! use press_plugin::{Call, PressPlugin, PressResult, Timeout, Value};
//!
//! fn run(call: &Call<'_>) -> PressResult {
//!     Ok(Value::Null)
//! }
//!
//! fn plugin() -> PressPlugin {
//!     PressPlugin::new("demo", "1.0.0")
//!         .executable("bin/demo-plugin")
//!         .function_with_timeout("run", Timeout::None, run)
//! }
//!
//! fn main() -> std::io::Result<()> {
//!     press_plugin::cli(plugin)
//! }
//! ```

pub mod protocol;

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use protocol::{
    Reader, Writer, MSG_CALL, MSG_CALLBACK, MSG_CALLBACK_RESULT, MSG_HELLO, MSG_HELLO_REPLY,
    MSG_RESULT, MSG_SHUTDOWN, PROTOCOL_VERSION,
};

/// A Press value as seen by a plugin. Arrays, foreign handles and cells have no
/// wire form: the host refuses to send them and reports a Press error.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    /// A Press error value. Returning one from a function reports a Press error.
    Error(String),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_number(&self) -> Option<f64> {
        match self {
            Value::Number(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Value::Bool(b)
    }
}

impl From<f64> for Value {
    fn from(n: f64) -> Self {
        Value::Number(n)
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Value::String(s.to_string())
    }
}

impl From<String> for Value {
    fn from(s: String) -> Self {
        Value::String(s)
    }
}

/// A plugin-side failure. It becomes a Press error value at the call site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    message: String,
}

impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Error {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<&str> for Error {
    fn from(s: &str) -> Self {
        Error::new(s)
    }
}

impl From<String> for Error {
    fn from(s: String) -> Self {
        Error::new(s)
    }
}

pub type PressResult = Result<Value, Error>;

/// How long the host waits for one call of a function before it treats the
/// plugin as hung. See `PROTOCOL.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timeout {
    /// Killed after the host's idle deadline (10 s unless `PRESS_PLUGIN_TIMEOUT_MS`
    /// says otherwise). The deadline resets on every frame, so a plugin that is
    /// talking to the host is never cut off.
    Default,
    /// No deadline. For functions that block for the lifetime of a program, such
    /// as a UI event loop.
    None,
}

impl Timeout {
    /// The manifest spelling of this timeout.
    pub fn as_str(self) -> &'static str {
        match self {
            Timeout::Default => "default",
            Timeout::None => "none",
        }
    }

    pub fn parse(value: &str) -> Option<Timeout> {
        match value {
            "default" => Some(Timeout::Default),
            "none" => Some(Timeout::None),
            _ => None,
        }
    }
}

/// One exported function as it appears in a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionSpec {
    pub name: String,
    pub timeout: Timeout,
}

/// The declarative half of a plugin: what `rho plugin install` validates and
/// what `rho build` pins. Produced from the same builder that serves calls, so
/// the manifest and the binary agree by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub tag: String,
    pub version: String,
    pub executable: String,
    pub functions: Vec<FunctionSpec>,
}

impl Manifest {
    /// JSON text of the manifest, in the layout `PROTOCOL.md` describes.
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\n");
        out.push_str("  \"manifest_version\": 1,\n");
        out.push_str(&format!("  \"protocol\": {},\n", PROTOCOL_VERSION));
        out.push_str(&format!("  \"tag\": \"{}\",\n", escape(&self.tag)));
        out.push_str(&format!("  \"version\": \"{}\",\n", escape(&self.version)));
        out.push_str(&format!(
            "  \"executable\": \"{}\",\n",
            escape(&self.executable)
        ));
        out.push_str("  \"functions\": [\n");
        for (i, f) in self.functions.iter().enumerate() {
            out.push_str(&format!(
                "    {{ \"name\": \"{}\", \"timeout\": \"{}\" }}{}\n",
                escape(&f.name),
                f.timeout.as_str(),
                if i + 1 == self.functions.len() {
                    ""
                } else {
                    ","
                }
            ));
        }
        out.push_str("  ]\n}\n");
        out
    }
}

fn escape(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

type Handler = Arc<dyn Fn(&[Value], u64) -> PressResult + Send + Sync>;

/// What one plugin call looks like to a handler.
pub struct Call<'a> {
    /// Arguments, already decoded from the wire.
    pub args: &'a [Value],
    /// Correlation id of this call. Needed by [`start_callback`].
    pub id: u64,
}

impl Call<'_> {
    /// Argument `index` as a string.
    pub fn str(&self, index: usize) -> Option<&str> {
        self.args.get(index).and_then(Value::as_str)
    }

    /// Argument `index` as a number.
    pub fn number(&self, index: usize) -> Option<f64> {
        self.args.get(index).and_then(Value::as_number)
    }

    /// Argument `index` as a boolean.
    pub fn boolean(&self, index: usize) -> Option<bool> {
        self.args.get(index).and_then(Value::as_bool)
    }

    /// Argument `index`, or a Press error naming what was expected.
    pub fn require_str(&self, index: usize, what: &str) -> Result<&str, Error> {
        self.str(index)
            .ok_or_else(|| Error::new(format!("expected a string for {what}")))
    }

    pub fn require_number(&self, index: usize, what: &str) -> Result<f64, Error> {
        self.number(index)
            .ok_or_else(|| Error::new(format!("expected a number for {what}")))
    }

    pub fn require_bool(&self, index: usize, what: &str) -> Result<bool, Error> {
        self.boolean(index)
            .ok_or_else(|| Error::new(format!("expected a boolean for {what}")))
    }
}

/// Builder for a plugin's tag, version, and exported functions.
pub struct PressPlugin {
    tag: String,
    version: String,
    executable: String,
    functions: Vec<(String, Timeout, Handler)>,
    main_thread: Option<MainThread>,
}

type MainThread = Box<dyn FnOnce(Arc<Context>) -> PressResult + Send>;

impl PressPlugin {
    pub fn new(tag: &str, version: &str) -> Self {
        let default_exe = format!("bin/{}", tag.to_ascii_lowercase());
        PressPlugin {
            tag: tag.to_string(),
            version: version.to_string(),
            executable: default_exe,
            functions: Vec::new(),
            main_thread: None,
        }
    }

    /// Sets the path of the plugin executable, relative to the directory that
    /// holds `plugin.json`. Defaults to `bin/<tag lowercase>`.
    pub fn executable(mut self, path: &str) -> Self {
        self.executable = path.to_string();
        self
    }

    /// Exports `name` as a Press-callable function under this plugin's tag.
    pub fn function<F>(self, name: &str, handler: F) -> Self
    where
        F: Fn(&Call<'_>) -> PressResult + Send + Sync + 'static,
    {
        self.function_with_timeout(name, Timeout::Default, handler)
    }

    /// Exports `name` with an explicit host timeout policy.
    pub fn function_with_timeout<F>(mut self, name: &str, timeout: Timeout, handler: F) -> Self
    where
        F: Fn(&Call<'_>) -> PressResult + Send + Sync + 'static,
    {
        self.functions.push((
            name.to_string(),
            timeout,
            Arc::new(move |args: &[Value], id: u64| handler(&Call { args, id })),
        ));
        self
    }

    /// Exports `name` with the raw argument list and call id. Use it with
    /// [`start_callback`] when the handler owns an event loop.
    pub fn function_with_id<F>(mut self, name: &str, timeout: Timeout, handler: F) -> Self
    where
        F: Fn(&[Value], u64) -> PressResult + Send + Sync + 'static,
    {
        self.functions
            .push((name.to_string(), timeout, Arc::new(handler)));
        self
    }

    /// Runs `hook` on the process' main thread while calls are dispatched from a
    /// worker thread.
    ///
    /// GUI toolkits require the event loop to own the main thread, but the
    /// protocol must keep answering calls while that loop runs. The hook starts
    /// the loop; it returns when the loop ends or the host shuts the plugin down.
    pub fn main_thread<F>(mut self, hook: F) -> Self
    where
        F: FnOnce(Arc<Context>) -> PressResult + Send + 'static,
    {
        self.main_thread = Some(Box::new(hook));
        self
    }

    /// The declared exports, in registration order.
    pub fn manifest(&self) -> Manifest {
        Manifest {
            tag: self.tag.clone(),
            version: self.version.clone(),
            executable: self.executable.clone(),
            functions: self
                .functions
                .iter()
                .map(|(name, timeout, _)| FunctionSpec {
                    name: name.clone(),
                    timeout: *timeout,
                })
                .collect(),
        }
    }

    /// Serves protocol requests on stdin and stdout until the host shuts the
    /// plugin down or closes the connection. Returns once every call in progress
    /// has written its answer.
    ///
    /// Calls run on their own thread, so a handler that blocks (a
    /// `timeout: "none"` event loop) cannot stop the plugin from answering other
    /// calls or from receiving callbacks the host starts on its own.
    pub fn serve(self) -> io::Result<()> {
        let ctx = Arc::new(Context {
            tag: self.tag,
            version: self.version,
            functions: self.functions,
            out: Arc::new(Mutex::new(io::stdout())),
            waiters: Arc::new((Mutex::new(BTreeMap::new()), Condvar::new())),
            next_id: Arc::new(AtomicU64::new(1)),
            stdin: Arc::new(Mutex::new(io::stdin())),
            closed: Arc::new(AtomicBool::new(false)),
            pending: Arc::new(Pending::default()),
        });
        *CONTEXT.lock().unwrap() = Some(ctx.clone());

        let dispatcher = {
            let ctx = ctx.clone();
            thread::spawn(move || dispatcher(ctx))
        };

        let result = match self.main_thread {
            Some(hook) => match catch_unwind(AssertUnwindSafe(|| hook(ctx.clone()))) {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(e)) => Err(io::Error::other(e.message)),
                Err(_) => Err(io::Error::other("the main thread hook panicked")),
            },
            None => match dispatcher.join() {
                Ok(result) => result,
                Err(_) => Err(io::Error::other("the plugin dispatcher panicked")),
            },
        };
        // Calls still running may hold a reply the host is waiting for.
        ctx.pending.wait_idle();
        *CONTEXT.lock().unwrap() = None;
        result
    }
}

/// Standard entry point for a plugin executable.
///
/// With `--print-manifest` the builder's metadata is written to stdout and the
/// process exits without touching stdin, which is how `rho plugin install` reads
/// a manifest from a built binary. Anything else serves the protocol.
pub fn cli<F>(build: F) -> io::Result<()>
where
    F: FnOnce() -> PressPlugin,
{
    if std::env::args().any(|a| a == "--print-manifest") {
        print!("{}", build().manifest().to_json());
        return Ok(());
    }
    build().serve()
}

// ---------------------------------------------------------------------------
// Shared plugin state
// ---------------------------------------------------------------------------

/// A waiting call, parked until the host answers its callback.
enum Waiter {
    Waiting,
    Answered(Result<Value, Error>),
}

/// State shared by handlers: identity, the write half of the socket, and the
/// callbacks this plugin is waiting on.
pub struct Context {
    tag: String,
    version: String,
    functions: Vec<(String, Timeout, Handler)>,
    out: Arc<Mutex<io::Stdout>>,
    /// Pending host callbacks, paired with a condvar the dispatcher signals.
    waiters: Arc<(Mutex<BTreeMap<u64, Waiter>>, Condvar)>,
    next_id: Arc<AtomicU64>,
    /// Only the dispatcher reads stdin, so frames are never stolen from a
    /// handler that is parked on a callback.
    stdin: Arc<Mutex<io::Stdin>>,
    closed: Arc<AtomicBool>,
    pending: Arc<Pending>,
}

/// Calls whose answer has not been written yet.
#[derive(Default)]
struct Pending {
    count: Mutex<usize>,
    idle: Condvar,
}

impl Pending {
    fn start(self: &Arc<Self>) -> PendingCall {
        *self.count.lock().unwrap() += 1;
        PendingCall(self.clone())
    }

    fn wait_idle(&self) {
        let mut count = self.count.lock().unwrap();
        while *count > 0 {
            count = self.idle.wait(count).unwrap();
        }
    }
}

/// Held by a call's thread until its answer is written.
struct PendingCall(Arc<Pending>);

impl Drop for PendingCall {
    fn drop(&mut self) {
        let mut count = self.0.count.lock().unwrap();
        *count -= 1;
        if *count == 0 {
            self.0.idle.notify_all();
        }
    }
}

impl Context {
    pub fn tag(&self) -> &str {
        &self.tag
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// True once the host has shut the plugin down or closed the connection.
    /// A main-thread hook that waits for work should poll this to know when to
    /// give up.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn send(&self, payload: Vec<u8>) -> io::Result<()> {
        let mut guard = self.out.lock().unwrap();
        protocol::write_frame(&mut *guard, &payload)?;
        guard.flush()
    }

    /// Read one frame, blocking. Returns `None` on a clean end of stream.
    fn read(&self) -> io::Result<Option<Vec<u8>>> {
        let mut guard = self.stdin.lock().unwrap();
        protocol::read_frame(&mut *guard)
    }

    fn answer(&self, id: u64, result: Result<Value, Error>) {
        let (lock, cv) = &*self.waiters;
        lock.lock().unwrap().insert(id, Waiter::Answered(result));
        cv.notify_all();
    }
}

static CONTEXT: Mutex<Option<Arc<Context>>> = Mutex::new(None);

fn context() -> Result<Arc<Context>, Error> {
    CONTEXT
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| Error::new("no plugin is serving this process"))
}

/// Returns the global plugin context, if a plugin is currently serving.
pub fn global_context() -> Option<Arc<Context>> {
    CONTEXT.lock().unwrap().clone()
}

/// Calls a zero-argument function that the host program exports, such as the
/// `view` function of a UI plugin, and waits for its value.
///
/// Other traffic keeps flowing while this blocks: the dispatcher answers calls
/// the host starts meanwhile, and a handler that is itself parked on a callback
/// is woken by that same dispatcher.
pub fn callback(name: &str) -> PressResult {
    let id = start_callback(name)?;
    wait_for(&context()?, id)
}

/// Starts a host callback without waiting, for a handler that owns an event loop
/// and must not block. Collect the answer later with [`take_callback`].
pub fn start_callback(name: &str) -> Result<u64, Error> {
    let ctx = context()?;
    let id = ctx.next_id.fetch_add(1, Ordering::Relaxed);
    ctx.waiters.0.lock().unwrap().insert(id, Waiter::Waiting);
    if let Err(e) = ctx.send(Writer::new(MSG_CALLBACK).u64(id).string(name).finish()) {
        ctx.waiters.0.lock().unwrap().remove(&id);
        return Err(Error::new(format!("host connection failed: {e}")));
    }
    Ok(id)
}

/// Non-blocking counterpart of [`start_callback`]: `None` while the host is still
/// running the function, otherwise the callback's value or error.
pub fn take_callback(id: u64) -> Option<PressResult> {
    let ctx = context().ok()?;
    let mut waiters = ctx.waiters.0.lock().unwrap();
    if !matches!(waiters.get(&id), Some(Waiter::Answered(_))) {
        return None;
    }
    match waiters.remove(&id) {
        Some(Waiter::Answered(result)) => Some(result),
        _ => None,
    }
}

/// Parks until the dispatcher stores this callback's answer. The dispatcher owns
/// stdin, so a handler waiting here never blocks frame delivery.
fn wait_for(ctx: &Arc<Context>, id: u64) -> PressResult {
    let (lock, cv) = &*ctx.waiters;
    let mut guard = lock.lock().unwrap();
    loop {
        if matches!(guard.get(&id), Some(Waiter::Answered(_))) {
            if let Some(Waiter::Answered(result)) = guard.remove(&id) {
                return result;
            }
        }
        if ctx.closed.load(Ordering::SeqCst) {
            guard.remove(&id);
            return Err(Error::new("host closed the connection"));
        }
        guard = cv.wait(guard).unwrap();
    }
}

/// Marks the connection closed and wakes every parked callback.
fn wake_all(ctx: &Arc<Context>) {
    ctx.closed.store(true, Ordering::SeqCst);
    // Taking the lock orders this notify after any waiter's closed check.
    let (lock, cv) = &*ctx.waiters;
    let _guard = lock.lock().unwrap();
    cv.notify_all();
}

/// Serves frames until the host closes the connection or shuts the plugin down.
/// Every exit wakes parked callbacks so none waits forever.
fn dispatcher(ctx: Arc<Context>) -> io::Result<()> {
    let result = dispatch_frames(&ctx);
    wake_all(&ctx);
    result
}

fn invalid(e: protocol::ProtocolError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.0)
}

/// Reads frames. Calls run on their own threads so a blocked handler cannot stall
/// the connection or a host callback.
fn dispatch_frames(ctx: &Arc<Context>) -> io::Result<()> {
    loop {
        let payload = match ctx.read()? {
            Some(payload) => payload,
            None => return Ok(()),
        };
        let mut r = Reader::new(&payload);
        let kind = r.u8().map_err(invalid)?;
        match kind {
            MSG_CALL => {
                let (id, name, args) = read_call(&mut r).map_err(invalid)?;
                let ctx = ctx.clone();
                let pending = ctx.pending.start();
                thread::spawn(move || {
                    let _pending = pending;
                    let value = handle_call(&ctx, id, &name, &args);
                    if let Err(e) = ctx.send(value) {
                        eprintln!("plugin {}: cannot answer call {id}: {e}", ctx.tag);
                    }
                });
            }
            MSG_CALLBACK_RESULT => {
                let id = r.u64().map_err(invalid)?;
                let value = r.value().map_err(invalid)?;
                r.finish().map_err(invalid)?;
                let result = match value {
                    Value::Error(message) => Err(Error::new(message)),
                    other => Ok(other),
                };
                ctx.answer(id, result);
            }
            MSG_HELLO => {
                let version = r.u16().map_err(invalid)?;
                if version != PROTOCOL_VERSION {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("host requested protocol {version}, plugin speaks {PROTOCOL_VERSION}"),
                    ));
                }
                ctx.send(
                    Writer::new(MSG_HELLO_REPLY)
                        .u16(PROTOCOL_VERSION)
                        .string(&ctx.tag)
                        .string(&ctx.version)
                        .finish(),
                )?;
            }
            MSG_SHUTDOWN => return Ok(()),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown message type {other}"),
                ))
            }
        }
    }
}

fn read_call(r: &mut Reader) -> Result<(u64, String, Vec<Value>), protocol::ProtocolError> {
    let id = r.u64()?;
    let name = r.string()?;
    let argc = r.u32()?;
    let mut args = Vec::new();
    for _ in 0..argc {
        args.push(r.value()?);
    }
    r.finish()?;
    Ok((id, name, args))
}

/// Runs one handler and returns the encoded RESULT frame. Panics and unknown
/// names become Press error values, never a broken connection.
fn handle_call(ctx: &Arc<Context>, id: u64, name: &str, args: &[Value]) -> Vec<u8> {
    let value = match ctx.functions.iter().find(|(n, _, _)| n == name) {
        None => Value::Error(format!("plugin {}: no function `{name}`", ctx.tag)),
        Some((_, _, handler)) => {
            match catch_unwind(AssertUnwindSafe(|| handler(args, id))) {
                Ok(Ok(value)) => value,
                Ok(Err(e)) => Value::Error(e.message),
                Err(_) => Value::Error(format!("plugin {}: function `{name}` panicked", ctx.tag)),
            }
        }
    };
    Writer::new(MSG_RESULT).u64(id).value(&value).finish()
}

