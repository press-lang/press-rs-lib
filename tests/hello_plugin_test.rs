//! Drives the `hello_plugin` example over its stdin/stdout like a Press host.

use press_plugin::protocol::{read_frame, write_frame, Reader, Writer, MSG_CALL, MSG_CALLBACK,
    MSG_CALLBACK_RESULT, MSG_HELLO, MSG_HELLO_REPLY, MSG_RESULT, MSG_SHUTDOWN, PROTOCOL_VERSION};
use press_plugin::Value;
use std::io::Write;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Host {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl Host {
    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hello_plugin"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn plugin");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        Host { child, stdin, stdout }
    }

    fn send(&mut self, payload: Vec<u8>) {
        write_frame(&mut self.stdin, &payload).unwrap();
        self.stdin.flush().unwrap();
    }

    fn recv(&mut self) -> Vec<u8> {
        read_frame(&mut self.stdout).unwrap().expect("plugin closed the pipe")
    }

    fn call(&mut self, id: u64, name: &str, args: &[Value]) -> Vec<u8> {
        let mut w = Writer::new(MSG_CALL).u64(id).string(name).u32(args.len() as u32);
        for a in args {
            w = w.value(a);
        }
        self.send(w.finish());
        self.recv()
    }

    fn hello(&mut self) -> (String, String) {
        self.send(Writer::new(MSG_HELLO).u16(PROTOCOL_VERSION).finish());
        let frame = self.recv();
        let mut r = Reader::new(&frame);
        assert_eq!(r.u8().unwrap(), MSG_HELLO_REPLY);
        assert_eq!(r.u16().unwrap(), PROTOCOL_VERSION);
        let tag = r.string().unwrap();
        let version = r.string().unwrap();
        r.finish().unwrap();
        (tag, version)
    }

    fn shutdown(mut self) {
        self.send(Writer::new(MSG_SHUTDOWN).finish());
        drop(self.stdin);
        assert!(self.child.wait().unwrap().success());
    }
}

fn result(frame: &[u8]) -> (u64, Value) {
    let mut r = Reader::new(frame);
    assert_eq!(r.u8().unwrap(), MSG_RESULT);
    let id = r.u64().unwrap();
    let value = r.value().unwrap();
    r.finish().unwrap();
    (id, value)
}

#[test]
fn hello_and_calls_round_trip() {
    let mut host = Host::start();
    assert_eq!(host.hello(), ("hello".to_string(), env!("CARGO_PKG_VERSION").to_string()));

    assert_eq!(result(&host.call(1, "greet", &[Value::from("press")])), (1, Value::from("hello, press")));
    assert_eq!(result(&host.call(2, "greet", &[])), (2, Value::from("hello, world")));
    assert_eq!(
        result(&host.call(3, "add", &[Value::Number(1.5), Value::Number(2.0)])),
        (3, Value::Number(3.5))
    );
    assert_eq!(
        result(&host.call(4, "negate", &[Value::Bool(true)])),
        (4, Value::Bool(false))
    );
    assert_eq!(
        result(&host.call(5, "echo", &[Value::from("same")])),
        (5, Value::from("same"))
    );

    // Plugin-level failures come back as error values, not protocol failures.
    assert_eq!(
        result(&host.call(6, "add", &[Value::from("x")])),
        (
            6,
            Value::Error("expected a number for the first addend".to_string())
        )
    );
    assert_eq!(
        result(&host.call(7, "missing", &[])),
        (7, Value::Error("plugin hello: no function `missing`".to_string()))
    );

    host.shutdown();
}

#[test]
fn callback_into_host_and_back() {
    let mut host = Host::start();
    host.hello();

    host.send(
        Writer::new(MSG_CALL).u64(10).string("view_through_host").u32(0).finish(),
    );
    let frame = host.recv();
    let mut r = Reader::new(&frame);
    assert_eq!(r.u8().unwrap(), MSG_CALLBACK);
    let callback_id = r.u64().unwrap();
    assert_eq!(r.string().unwrap(), "view");
    r.finish().unwrap();

    // The host answers while the plugin is still inside view_through_host.
    host.send(Writer::new(MSG_CALLBACK_RESULT).u64(callback_id).value(&Value::from("ui")).finish());
    assert_eq!(result(&host.recv()), (10, Value::from("ui")));

    // A host callback that fails surfaces as a Press error from the call.
    host.send(Writer::new(MSG_CALL).u64(11).string("view_through_host").u32(0).finish());
    let frame = host.recv();
    let mut r = Reader::new(&frame);
    assert_eq!(r.u8().unwrap(), MSG_CALLBACK);
    let callback_id = r.u64().unwrap();
    host.send(
        Writer::new(MSG_CALLBACK_RESULT)
            .u64(callback_id)
            .value(&Value::Error("view is not defined".to_string()))
            .finish(),
    );
    assert_eq!(result(&host.recv()), (11, Value::Error("view is not defined".to_string())));

    host.shutdown();
}

#[test]
fn nested_call_while_callback_pending() {
    let mut host = Host::start();
    host.hello();

    host.send(Writer::new(MSG_CALL).u64(20).string("view_through_host").u32(0).finish());
    let frame = host.recv();
    let mut r = Reader::new(&frame);
    assert_eq!(r.u8().unwrap(), MSG_CALLBACK);
    let callback_id = r.u64().unwrap();

    // The host calls back into the plugin before answering the callback.
    assert_eq!(result(&host.call(21, "greet", &[Value::from("nested")])), (21, Value::from("hello, nested")));

    host.send(Writer::new(MSG_CALLBACK_RESULT).u64(callback_id).value(&Value::Number(7.0)).finish());
    assert_eq!(result(&host.recv()), (20, Value::Number(7.0)));

    host.shutdown();
}

#[test]
fn a_blocked_call_does_not_hold_up_the_connection() {
    let mut host = Host::start();
    host.hello();

    // `hang` sleeps for minutes. The host must still get an answer for the next
    // call, which is what lets a UI event loop and normal calls coexist.
    host.send(Writer::new(MSG_CALL).u64(30).string("hang").u32(0).finish());
    assert_eq!(
        result(&host.call(31, "greet", &[Value::from("while blocked")])),
        (31, Value::from("hello, while blocked"))
    );

    // A call the host abandons is simply never answered; the plugin keeps going.
    host.send(Writer::new(MSG_SHUTDOWN).finish());
    drop(host.stdin);
    let _ = host.child.wait();
}

#[test]
fn an_event_loop_runs_many_callbacks_in_one_call() {
    let mut host = Host::start();
    host.hello();

    host.send(Writer::new(MSG_CALL).u64(40).string("drive_view").u32(0).finish());
    let mut frames = 0;
    let answer = loop {
        let frame = host.recv();
        let mut r = Reader::new(&frame);
        match r.u8().unwrap() {
            MSG_CALLBACK => {
                let id = r.u64().unwrap();
                assert_eq!(r.string().unwrap(), "view");
                frames += 1;
                let value = if frames == 3 {
                    Value::from("quit")
                } else {
                    Value::Null
                };
                host.send(
                    Writer::new(MSG_CALLBACK_RESULT)
                        .u64(id)
                        .value(&value)
                        .finish(),
                );
            }
            MSG_RESULT => {
                r.u64().unwrap();
                break r.value().unwrap();
            }
            other => panic!("unexpected message {other}"),
        }
    };
    assert_eq!(frames, 3);
    assert_eq!(answer, Value::Number(3.0));
    host.shutdown();
}

#[test]
fn protocol_mismatch_exits_with_error() {
    let mut host = Host::start();
    host.send(Writer::new(MSG_HELLO).u16(PROTOCOL_VERSION + 1).finish());
    drop(host.stdin);
    assert!(!host.child.wait().unwrap().success());
}
