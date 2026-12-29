//! Session tests (INTERNALS 22.3): a scripted worker drives the host's side of VEP/1, in
//! process over pipes, or as a real child process (this test binary re-run with `V2_WORKER`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::thread::JoinHandle;

use super::*;
use crate::config::Config;
use crate::engines::registry::Registry;
use crate::engines::resolve::{Lookup, Origin, ProbeCache, ProbeOutcome, Prober};
use crate::engines::spec::{builtins, Version};
use crate::runtime::builtins::{BuiltinDef, Out};
use crate::runtime::call::ParamSpec;
use crate::runtime::error::fail;
use crate::runtime::value::{Callable, Func};
use crate::syntax::span::{FileId, SourceMap};

const ALL_CAPS: [&str; 4] = ["modules", "handles", "kwargs", "reverse"];

/// The worker's end of a session.
struct Worker<R: Read, W: Write> {
    r: FrameReader<R>,
    w: W,
}

impl<R: Read, W: Write> Worker<R, W> {
    fn recv(&mut self) -> Json {
        let line = self.r.read_line().expect("a host frame").expect("not the end of input");
        serde_json::from_slice(&line).expect("a JSON frame")
    }

    fn recv_t(&mut self, t: &str) -> Json {
        let f = self.recv();
        assert_eq!(f["t"], t, "{f}");
        f
    }

    /// The end of input: the host closed its side.
    fn recv_end(&mut self) {
        assert!(matches!(self.r.read_line(), Ok(None)), "the host's side closed");
    }

    fn send(&mut self, j: Json) {
        let mut b = serde_json::to_vec(&j).unwrap();
        b.push(b'\n');
        self.raw(&b);
    }

    fn raw(&mut self, b: &[u8]) {
        self.w.write_all(b).unwrap();
        self.w.flush().unwrap();
    }

    fn hello(&mut self, version: &str) {
        self.send(json!({"t":"hello","vep":1,"version":version,"pid":4242,"caps":ALL_CAPS}));
    }

    fn start(&mut self) {
        self.hello("3.12.1");
        let init = self.recv_t("init");
        self.send(json!({"t":"ret","id":init["id"],"value":null}));
    }

    fn ret(&mut self, request: &Json, value: Json) {
        self.send(json!({"t":"ret","id":request["id"],"value":value}));
    }
}

struct NoProbe;

impl Prober for NoProbe {
    fn probe(&self, _: &[OsString], _: &[(OsString, OsString)], _: Option<std::time::Duration>) -> ProbeOutcome {
        ProbeOutcome::SpawnFailed("no probes in session tests".into())
    }
}

fn py() -> Rc<ResolvedEngine> {
    let spec = builtins().into_iter().next().map(Rc::new).unwrap();
    Rc::new(ResolvedEngine {
        spec,
        origin: Origin::Path,
        argv: vec!["python".into()],
        version: Some(Version(3, 12, 1)),
        skipped: Vec::new(),
    })
}

/// An interpreter with one source file, an empty config and captured stdout.
fn interp() -> (Interp, Rc<RefCell<Vec<u8>>>) {
    let cfg = Config { root: PathBuf::from("C:/proj"), ..Config::default() };
    let reg = Registry::new(Rc::new(cfg), Box::new(NoProbe), Lookup::default(), ProbeCache::off());
    let mut it = Interp::new(SourceMap::new(), HashMap::new(), 2 << 20, reg);
    it.sm.add(PathBuf::from("C:/proj/main.v2"), "main.v2".into(), "x\n");
    let (out, buf) = Out::capture();
    it.out = out;
    (it, buf)
}

fn at() -> Span {
    Span { file: FileId(0), lo: 0, hi: 1, line: 1, col: 1 }
}

fn no_timeouts() -> Timeouts {
    Timeouts { startup: None, call: None }
}

type PipeWorker = Worker<std::io::PipeReader, std::io::PipeWriter>;

/// A scripted step and what the host should then raise.
type Case = (fn(&mut PipeWorker), &'static str, &'static str);
type Violation = (fn(&mut PipeWorker, &Json), &'static str);

/// A session whose worker is `script`, on its own thread, over pipes.
fn scripted(it: &mut Interp, script: impl FnOnce(PipeWorker) + Send + 'static) -> (SessionId, JoinHandle<()>) {
    scripted_engine(it, py(), script)
}

fn scripted_engine(it: &mut Interp, engine: Rc<ResolvedEngine>, script: impl FnOnce(PipeWorker) + Send + 'static) -> (SessionId, JoinHandle<()>) {
    let (host_r, worker_w) = std::io::pipe().unwrap();
    let (worker_r, host_w) = std::io::pipe().unwrap();
    let t = std::thread::spawn(move || script(Worker { r: FrameReader::new(worker_r), w: worker_w }));
    let s = it.attach_session(engine, Box::new(host_r), Box::new(host_w), None, no_timeouts());
    (s, t)
}

/// `scripted`, its handshake done: `script` goes on from there.
fn ready(it: &mut Interp, script: impl FnOnce(PipeWorker) + Send + 'static) -> (SessionId, JoinHandle<()>) {
    let (s, t) = scripted(it, |mut w| {
        w.start();
        script(w)
    });
    it.handshake(s, at()).unwrap();
    (s, t)
}

fn call(name: &str) -> Json {
    json!({"t":"call","target":{"unit":"0:0","name":name},"args":[],"kwargs":{}})
}

fn err_of<T>(r: Exec<T>) -> Rc<ErrorValue> {
    match r {
        Err(Flow::Error(e)) => e,
        Err(other) => panic!("not an error: {other:?}"),
        Ok(_) => panic!("not an error"),
    }
}

#[test]
fn handshake_and_init() {
    let (mut it, _) = interp();
    let (s, t) = scripted(&mut it, |mut w| {
        w.raw(b"preload noise from sitecustomize\n");
        w.hello("3.12.1");
        let init = w.recv_t("init");
        assert_eq!(init["project_root"], "C:/proj");
        assert!(init.get("paths").is_none(), "init carries only the project root (9.3)");
        w.ret(&init, Json::Null);
        w.recv_t("bye");
        w.recv_end();
    });
    it.handshake(s, at()).expect("ready");
    assert!(matches!(it.sessions[s].state, State::Ready));
    assert_eq!(it.sessions[s].hello.as_ref().map(|h| h.pid), Some(4242));
    it.shutdown_sessions();
    t.join().unwrap();
}

#[test]
fn handshake_failures() {
    let cases: Vec<Case> = vec![
        (|w| w.send(json!({"t":"ret","id":1,"value":null})), "ProtocolError", "language 'py' sent 'ret' before hello"),
        // ch. 21: `out` too, the frame a worker might plausibly send early.
        (|w| w.send(json!({"t":"out","stream":"stdout","text":"x"})), "ProtocolError", "language 'py' sent 'out' before hello"),
        (|w| w.send(json!({"t":"hello","vep":1})), "ProtocolError", "language 'py' broke the protocol: 'hello' frame without 'caps'"),
        (
            |w| w.send(json!({"t":"hello","vep":2,"version":"1","pid":1,"caps":[]})),
            "ProtocolError",
            "language 'py' speaks VEP/2; this V2 speaks VEP/1",
        ),
        (|w| w.hello("3.6.8"), "LangNotFoundError", "Python 3.6.8 at python is too old (needs 3.10+)"),
        (
            |w| {
                w.hello("3.12.1");
                let init = w.recv_t("init");
                w.send(json!({"t":"err","id":init["id"],"error":{"type":"ImportError","message":"boom","trace":[]}}));
            },
            "LangCrashError",
            "language 'py' failed to start: boom",
        ),
        (|_| {}, "LangCrashError", "language 'py' exited during startup (an unknown exit status); see its error output above, if any"),
    ];
    for (script, kind, message) in cases {
        let (mut it, _) = interp();
        let (s, t) = scripted(&mut it, move |mut w| script(&mut w));
        let e = err_of(it.handshake(s, at()));
        assert_eq!((&*e.kind, e.message.split(" (got:").next().unwrap()), (kind, message));
        assert!(matches!(it.sessions[s].state, State::Dead(_)));
        t.join().unwrap();
        // Every later use fails without contacting the worker; a failed start re-raises.
        let again = err_of(it.request(s, call("f"), "a call to 'f'", at()));
        if kind == "LangNotFoundError" {
            assert_eq!(&*again.message, message);
        } else {
            assert!(again.message.starts_with("language 'py' is not running (stopped earlier: "), "{}", again.message);
        }
    }
}

#[test]
fn replies_echo_ids_and_out_comes_first() {
    let (mut it, stdout) = interp();
    let (s, t) = ready(&mut it, |mut w| {
        let c = w.recv_t("call");
        assert_eq!(c["id"], 2, "init was request 1");
        w.send(json!({"t":"out","stream":"stdout","text":"hi\n"}));
        w.send(json!({"t":"out","stream":"stderr","text":"to stderr\n"}));
        w.ret(&c, json!({"$v2":"int","v":"9007199254740993"}));
        let c = w.recv_t("call");
        w.ret(&c, json!([1.0, "x"]));
        w.recv_t("bye");
        w.send(json!({"t":"out","stream":"stdout","text":"after bye\n"}));
    });
    let r = it.request(s, call("f"), "a call to 'f'", at()).unwrap();
    assert!(matches!(r.value, Value::Int(9007199254740993)));
    assert_eq!(String::from_utf8_lossy(&stdout.borrow()), "hi\n", "out before ret");
    let r = it.request(s, call("g"), "a call to 'g'", at()).unwrap();
    assert!(matches!(r.value, Value::List(_)));
    assert!(matches!(it.sessions[s].state, State::Ready));
    it.shutdown_sessions();
    assert!(String::from_utf8_lossy(&stdout.borrow()).ends_with("after bye\n"), "output after bye is drained");
    assert!(matches!(it.sessions[s].state, State::Closed));
    t.join().unwrap();
}

#[test]
fn protocol_violations_are_fatal_then_not_running() {
    let scripts: Vec<Violation> = vec![
        (|w, c| w.send(json!({"t":"ret","id":c["id"].as_u64().unwrap() + 7,"value":null})), "reply to request 9, which is not the innermost pending request"),
        (|w, _| w.raw(b"not a frame\n"), "not valid JSON (expected ident at line 1 column 2)"),
        (|w, _| w.raw(b"[1]\n"), "a line that is not a JSON object"),
        (|w, _| w.send(json!({"t":"load","id":1})), "a 'load' frame, which a worker may not send"),
        (|w, c| w.ret(c, json!({"$v2":"nope"})), "an unknown '$v2' tag 'nope'"),
    ];
    for (script, what) in scripts {
        let (mut it, _) = interp();
        let (s, t) = ready(&mut it, move |mut w| {
            let c = w.recv_t("call");
            script(&mut w, &c);
            w.recv_end();
        });
        let e = err_of(it.request(s, call("f"), "a call to 'f'", at()));
        assert_eq!(&*e.kind, "ProtocolError");
        assert!(e.message.starts_with(&format!("language 'py' broke the protocol: {what} (got: ")), "{}", e.message);
        let again = err_of(it.request(s, call("f"), "a call to 'f'", at()));
        assert_eq!(&*again.message, "language 'py' is not running (stopped earlier: broke the protocol); languages are not restarted");
        t.join().unwrap();
    }
}

#[test]
fn eof_is_engine_crashed() {
    let (mut it, _) = interp();
    let (s, t) = ready(&mut it, |mut w| {
        w.recv_t("call");
    });
    let e = err_of(it.request(s, call("ratio"), "a call to 'ratio'", at()));
    assert_eq!(&*e.kind, "LangCrashError");
    assert_eq!(&*e.message, "language 'py' (pid 4242) exited during a call to 'ratio' (an unknown exit status); see its error output above, if any");
    let again = err_of(it.request(s, call("f"), "a call to 'f'", at()));
    assert_eq!(&*again.message, "language 'py' is not running (stopped earlier: exited during a call to 'ratio' at main.v2:1); languages are not restarted");
    t.join().unwrap();
}

fn add(_: &mut Interp, args: Vec<Value>, _: Span) -> Exec<Value> {
    match (&args[0], &args[1]) {
        (Value::Int(a), Value::Int(b)) => Ok(Value::Int(a + b)),
        _ => fail("ValueError", "add() wants two ints"),
    }
}

static ADD: BuiltinDef = BuiltinDef { name: "add", params: &[ParamSpec::req("a"), ParamSpec::req("b")], f: add };

fn quit(_: &mut Interp, _: Vec<Value>, _: Span) -> Exec<Value> {
    Err(Flow::Exit(7))
}

static QUIT: BuiltinDef = BuiltinDef { name: "quit", params: &[], f: quit };

fn func(def: &'static BuiltinDef) -> Value {
    Value::Func(Func::new(Callable::Builtin(def)))
}

/// `call` with one V2 function as its argument, encoded for session `s`.
fn call_with(it: &mut Interp, s: SessionId, f: &Value) -> Json {
    let Part::Json(arg) = it.wire(s).encode(f, "args[0]").unwrap() else { panic!("a function goes as a tag") };
    json!({"t":"call","target":{"unit":"0:0","name":"apply"},"args":[arg],"kwargs":{}})
}

#[test]
fn callbacks_into_v2() {
    let (mut it, _) = interp();
    let (s, t) = ready(&mut it, |mut w| {
        let c = w.recv_t("call");
        let f = c["args"][0].clone();
        assert_eq!((f["$v2"].as_str(), f["name"].as_str()), (Some("fn"), Some("add")));
        let id = f["id"].as_u64().unwrap();
        // A call with an unknown id gets an err; the session stays usable (9.5).
        w.send(json!({"t":"call","id":1,"target":{"fn":77},"args":[],"kwargs":{}}));
        let r = w.recv_t("err");
        assert_eq!((r["id"].as_u64(), r["error"]["type"].as_str(), r["error"]["message"].as_str()), (Some(1), Some("ProtocolError"), Some("unknown callable id 77")));
        // Positional and named arguments.
        w.send(json!({"t":"call","id":2,"target":{"fn":id},"args":[2],"kwargs":{"b":3}}));
        let r = w.recv_t("ret");
        assert_eq!((r["id"].as_u64(), r["value"].as_i64()), (Some(2), Some(5)));
        // A V2 error goes back with its tag (9.6) ...
        w.send(json!({"t":"call","id":3,"target":{"fn":id},"args":["x", 1],"kwargs":{}}));
        let r = w.recv_t("err");
        assert_eq!(r["error"]["type"], "ValueError");
        let tag = r["error"]["v2"].clone();
        assert_eq!(tag["$v2"], "error");
        // ... and comes back unchanged when the foreign code doesn't catch it.
        w.send(json!({"t":"err","id":c["id"],"error":{"type":"ValueError","message":"add() wants two ints","trace":[],"v2":tag}}));
        w.recv_t("bye");
    });
    let frame = call_with(&mut it, s, &func(&ADD));
    let e = err_of(it.request(s, frame, "a call to 'apply'", at()));
    assert_eq!((&*e.kind, &*e.message), ("ValueError", "add() wants two ints"));
    it.shutdown_sessions();
    t.join().unwrap();
}

#[test]
fn a_worker_reads_stdin_through_the_function_of_init() {
    // 9.3, 9.9: bytes that a worker gives back come next, before what was held, also for "ready". (What is held is given
    // without a read, so this test's own stdin stays out of it.)
    let (mut it, _) = interp();
    let (s, t) = scripted(&mut it, |mut w| {
        w.hello("3.12.1");
        let init = w.recv_t("init");
        w.ret(&init, Json::Null);
        let c = w.recv_t("call");
        let mut stdin = |what: Json| {
            w.send(json!({"t":"call","id":1,"target":{"fn":init["stdin"]["id"]},"args":[what],"kwargs":{}}));
            w.recv()
        };
        let bytes = |b64: &str| json!({"$v2":"bytes","b64":b64});
        assert_eq!(stdin(bytes("dHdvCg=="))["value"], Json::Null);
        assert_eq!(stdin(bytes("b25lCg=="))["value"], Json::Null);
        assert_eq!(stdin(json!("ready"))["value"], bytes("b25lCnR3bwo="), "what went back last comes first");
        assert_eq!(stdin(bytes("Cg=="))["value"], Json::Null);
        assert_eq!(stdin(json!("some"))["value"], bytes("Cg=="));
        assert_eq!(stdin(json!("all"))["error"]["message"], "stdin() takes \"some\", \"ready\" or the bytes to give back");
        w.ret(&c, Json::Null);
        w.recv_t("bye");
    });
    it.handshake(s, at()).unwrap();
    it.request(s, call("reads"), "a call to 'reads'", at()).unwrap();
    it.shutdown_sessions();
    t.join().unwrap();
}

fn unconvertible(_: &mut Interp, _: Vec<Value>, _: Span) -> Exec<Value> {
    fail("ConvertError", "can't convert it")
}

static UNCONVERTIBLE: BuiltinDef = BuiltinDef { name: "unconvertible", params: &[], f: unconvertible };

#[test]
fn a_convert_error_is_a_marshal_error_on_the_wire() {
    // 11.5: VEP/1 is frozen. A callback's ConvertError reaches the worker as `type` MarshalError
    // (its tag holds the V2 error as it is), and an adapter's MarshalError without a tag, as one
    // written before 11.5 sends it, is a ConvertError in V2.
    let (mut it, _) = interp();
    let (s, t) = ready(&mut it, |mut w| {
        let c = w.recv_t("call");
        w.send(json!({"t":"call","id":1,"target":{"fn":c["args"][0]["id"]},"args":[],"kwargs":{}}));
        let r = w.recv_t("err");
        assert_eq!((r["error"]["type"].as_str(), r["error"]["v2"]["type"].as_str()), (Some("MarshalError"), Some("ConvertError")));
        w.send(json!({"t":"err","id":c["id"],"error":{"type":"MarshalError","message":"can't convert it","foreign_type":null,"trace":[]}}));
        w.recv_t("bye");
    });
    let frame = call_with(&mut it, s, &func(&UNCONVERTIBLE));
    let e = err_of(it.request(s, frame, "a call to 'apply'", at()));
    assert_eq!((&*e.kind, &*e.message, e.foreign_type.as_deref()), ("ConvertError", "can't convert it", None));
    it.shutdown_sessions();
    t.join().unwrap();
}

fn refuse(_: &mut Interp, _: Vec<Value>, _: Span) -> Exec<Value> {
    let mut e = ErrorValue::new("Mine", "no good");
    e.data = Value::Int(7);
    Err(Flow::Error(Rc::new(e)))
}

static REFUSE: BuiltinDef = BuiltinDef { name: "refuse", params: &[], f: refuse };

#[test]
fn an_error_sent_during_init_comes_back_whole_from_the_first_block() {
    // 9.6, 9.8: a worker may call V2 while it answers `init` too, and raise the error it got when
    // its first block runs. What its language couldn't keep of the error, here its data, V2 still has.
    let (mut it, _) = interp();
    let (s, t) = scripted(&mut it, |mut w| {
        w.hello("3.12.1");
        let init = w.recv_t("init");
        w.send(json!({"t":"call","id":1,"target":{"route":0},"args":[],"kwargs":{}}));
        let mut error = w.recv_t("err")["error"].clone();
        error["v2"]["data"] = Json::Null;
        w.ret(&init, Json::Null);
        let c = w.recv_t("call");
        w.send(json!({"t":"err","id":c["id"],"error":error}));
        w.recv_t("bye");
    });
    it.routes.push(crate::engines::imports::Route::Target(func(&REFUSE)));
    it.handshake(s, at()).unwrap();
    let e = err_of(it.request(s, call("f"), "a call to 'f'", at()));
    assert_eq!((&*e.kind, &*e.message), ("Mine", "no good"));
    assert!(matches!(e.data, Value::Int(7)), "{:?}", e.data);
    it.shutdown_sessions();
    t.join().unwrap();
}

#[test]
fn exit_in_a_callback_sends_no_reply() {
    let (mut it, _) = interp();
    let (s, t) = ready(&mut it, |mut w| {
        let c = w.recv_t("call");
        w.send(json!({"t":"call","id":1,"target":{"fn":c["args"][0]["id"]},"args":[],"kwargs":{}}));
        // No reply to the call: the next frame is bye (6.5, 9.7).
        w.recv_t("bye");
    });
    let frame = call_with(&mut it, s, &func(&QUIT));
    assert!(matches!(it.request(s, frame, "a call to 'apply'", at()), Err(Flow::Exit(7))));
    it.shutdown_sessions();
    t.join().unwrap();
}

#[test]
fn cross_language_depth_limit_both_ways() {
    let (mut it, _) = interp();
    let (s, t) = ready(&mut it, |mut w| {
        let c = w.recv_t("call");
        let id = c["args"][0]["id"].clone();
        // The host is at depth 64 while it waits: a call into V2 would be the 65th.
        w.send(json!({"t":"call","id":1,"target":{"fn":id},"args":[1, 2],"kwargs":{}}));
        let r = w.recv_t("err");
        assert_eq!((r["error"]["type"].as_str(), r["error"]["message"].as_str()), (Some("RecursionError"), Some("cross-language call depth limit (64) exceeded")));
        w.ret(&c, Json::Null);
        w.recv_t("bye");
    });
    let frame = call_with(&mut it, s, &func(&ADD));
    it.xdepth = MAX_XDEPTH - 1;
    it.request(s, frame, "a call to 'apply'", at()).expect("the 64th crossing is fine");
    it.xdepth = MAX_XDEPTH;
    let e = err_of(it.request(s, call("f"), "a call to 'f'", at()));
    assert_eq!((&*e.kind, &*e.message), ("RecursionError", "cross-language call depth limit (64) exceeded"));
    it.xdepth = 0;
    it.shutdown_sessions();
    t.join().unwrap();
}

#[test]
fn releases_ride_the_next_frame() {
    // 9.10, 11.2: dropped handles queue their ids and the next frame to that worker carries
    // them, however many; a statement boundary sends nothing on its own.
    let (mut it, _) = interp();
    let (s, t) = ready(&mut it, |mut w| {
        let c = w.recv_t("call");
        let handles: Vec<Json> = (1..=3).map(|i| json!({"$v2":"h","id":i,"type":"Thing"})).collect();
        w.ret(&c, Json::Array(handles));
        // The three dropped handles come before the next request, in one frame.
        let r = w.recv_t("release");
        assert_eq!(r["h"], json!([1, 2, 3]));
        let c = w.recv_t("call");
        let many: Vec<Json> = (10..266).map(|i| json!({"$v2":"h","id":i,"type":"Thing"})).collect();
        w.ret(&c, Json::Array(many));
        let r = w.recv_t("release");
        assert_eq!(r["h"].as_array().map(Vec::len), Some(256), "carried by the next request");
        let c = w.recv_t("call");
        w.ret(&c, Json::Null);
        w.recv_t("bye");
    });
    let r = it.request(s, call("f"), "a call to 'f'", at()).unwrap();
    drop(r);
    let r = it.request(s, call("g"), "a call to 'g'", at()).unwrap();
    drop(r);
    let prog = crate::syntax::parser::parse_str("let y = 1").unwrap();
    it.run(FileId(0), &prog).unwrap();
    assert_eq!(it.sessions[s].releases.borrow().len(), 256, "nothing sent at the statement boundary");
    it.request(s, call("h"), "a call to 'h'", at()).unwrap();
    it.shutdown_sessions();
    t.join().unwrap();
}

#[test]
fn worker_command_and_env() {
    let adapter = PathBuf::from("/run/adapters/py.py");
    let (argv, env) = worker_command(&py(), &adapter);
    assert_eq!(argv, [OsString::from("python"), "-B".into(), "-u".into(), adapter.clone().into_os_string()]);
    assert!(env.contains(&("PYTHONUTF8".into(), "1".into())) && env.contains(&("PYTHONIOENCODING".into(), "utf-8".into())));
    // js: Node finds packages itself; V2 sets no NODE_PATH (an inherited one stays as it is).
    let (argv, env) = worker_command(&js(), &adapter);
    assert_eq!(argv, [OsString::from("node"), "--disable-warning=MODULE_TYPELESS_PACKAGE_JSON".into(), adapter.clone().into_os_string()]);
    assert!(!env.iter().any(|(k, _)| k == "NODE_PATH"), "{env:?}");
    // A Node that strips the types of .ts files only when asked gets the flag (7.2).
    for (version, flag) in [(Version(22, 13, 0), true), (Version(22, 17, 9), true), (Version(22, 18, 0), false), (Version(23, 5, 0), true), (Version(23, 6, 0), false), (Version(24, 0, 0), false)] {
        let older = ResolvedEngine { spec: js().spec.clone(), origin: Origin::Path, argv: vec!["node".into()], version: Some(version), skipped: Vec::new() };
        let (argv, _) = worker_command(&older, &adapter);
        assert_eq!(argv.iter().any(|a| a == "--experimental-strip-types"), flag, "{version}");
        assert_eq!(argv.iter().any(|a| a == "--disable-warning=ExperimentalWarning"), flag, "{version}");
        assert_eq!(argv.last(), Some(&adapter.clone().into_os_string()), "the adapter stays last");
    }
}

#[test]
fn exit_phrases() {
    assert_eq!(exit_phrase(Some(&ExitInfo { code: Some(1), signal: None })), "exited with code 1");
    assert_eq!(exit_phrase(None), "exited");
    assert_eq!(secs(Duration::from_secs(5)), "5 s");
    assert_eq!(secs(Duration::from_millis(300)), "0.3 s");
}

// ---------------------------------------------------------------------------------------------
// Real worker processes: this test binary re-run as the worker

/// argv and env that run this test binary as the worker named `script` (`worker_main`).
fn worker(script: &str) -> (Vec<OsString>, Vec<(OsString, OsString)>) {
    let exe = std::env::current_exe().expect("the test binary");
    let argv = ["--exact", "engines::session::tests::worker_main", "--nocapture", "--test-threads=1"];
    let argv = std::iter::once(exe.into_os_string()).chain(argv.into_iter().map(OsString::from)).collect();
    (argv, vec![("V2_WORKER".into(), script.into())])
}

/// The worker process: does nothing unless `V2_WORKER` names a script. libtest's
/// "running 1 test" line comes before `hello`: preload noise for the host (9.3).
#[test]
fn worker_main() {
    let Ok(script) = std::env::var("V2_WORKER") else { return };
    let mut w = Worker { r: FrameReader::new(std::io::stdin()), w: std::io::stdout() };
    // libtest has printed "test ...worker_main ... " without a line end: finish that line, so
    // it is noise and `hello` gets a line of its own.
    w.raw(b"\n");
    match script.as_str() {
        "serve" => {
            w.start();
            loop {
                let f = w.recv();
                match f["t"].as_str() {
                    Some("call") => w.ret(&f, json!(f["target"]["name"])),
                    Some("bye") => std::process::exit(0),
                    _ => std::process::exit(2),
                }
            }
        }
        "crash" => {
            w.start();
            w.recv_t("call");
            std::process::exit(3);
        }
        // Its output ends a moment before it does.
        "crash_slowly" => {
            w.start();
            w.recv_t("call");
            // SAFETY: nothing here writes to fd 1 or opens a file after this.
            unsafe { libc::close(1) };
            std::thread::sleep(Duration::from_millis(50));
            std::process::exit(3);
        }
        "slow" => {
            w.start();
            let f = w.recv_t("call");
            if f["target"]["name"] == "reverse" {
                // Call V2 back, which takes 600 ms: not this worker's time (8.5).
                w.send(json!({"t":"call","id":1,"target":{"fn":f["args"][0]["id"]},"args":[],"kwargs":{}}));
                w.recv_t("ret");
                w.ret(&f, json!("done"));
                w.recv_t("call");
            }
            std::thread::sleep(Duration::from_secs(20));
        }
        "late" => {
            std::thread::sleep(Duration::from_secs(20));
        }
        "ignore_bye" => {
            w.start();
            w.recv_t("bye");
            std::thread::sleep(Duration::from_secs(20));
        }
        // Its output ends at `bye`; it goes on for 0.3 s, or for 20.
        "closes_slowly" | "closes_and_stays" => {
            w.start();
            w.recv_t("bye");
            // SAFETY: nothing here writes to fd 1 or opens a file after this.
            unsafe { libc::close(1) };
            std::thread::sleep(Duration::from_millis(if script == "closes_slowly" { 300 } else { 20_000 }));
            std::process::exit(0);
        }
        "idle_exit" => {
            w.start();
            std::process::exit(5);
        }
        // Exit output larger than a pipe buffer (8.7).
        "bye_flood" => {
            w.start();
            w.recv_t("bye");
            let text = "x".repeat(16 << 10);
            for _ in 0..64 {
                w.send(json!({"t":"out","stream":"stdout","text":text}));
            }
            std::process::exit(0);
        }
        "hang_after_reverse" => {
            w.start();
            let f = w.recv_t("call");
            w.send(json!({"t":"call","id":1,"target":{"fn":f["args"][0]["id"]},"args":[],"kwargs":{}}));
            w.recv_t("ret");
            std::thread::sleep(Duration::from_secs(20));
        }
        // A wrapper that holds the program's output until it ends (`conda run`): its hello comes, then the end.
        "hello_exit" => {
            w.hello("3.12.1");
            std::process::exit(0);
        }
        other => panic!("unknown worker script {other}"),
    }
}

fn start(it: &mut Interp, script: &str, timeouts: Timeouts) -> Exec<SessionId> {
    let (argv, env) = worker(script);
    let engine = ResolvedEngine { argv: argv.clone(), ..(*py()).clone() };
    it.start_session(Rc::new(engine), &argv, &env, timeouts, at())
}

#[test]
fn spawned_worker_lifecycle() {
    let _serial = crate::engines::process::tests::serial();
    let (mut it, _) = interp();
    let s = start(&mut it, "serve", no_timeouts()).expect("started");
    let r = it.request(s, call("hello"), "a call to 'hello'", at()).unwrap();
    assert!(matches!(r.value, Value::Str(v) if &*v == "hello"));
    // One that ends at `bye` ended in time: no note (8.7).
    assert_eq!(it.shutdown_sessions(), Vec::<String>::new());
    assert!(matches!(it.sessions[s].state, State::Closed));
}

#[test]
fn a_crash_during_a_call_names_the_exit_code() {
    let _serial = crate::engines::process::tests::serial();
    for script in ["crash", "crash_slowly"] {
        let (mut it, _) = interp();
        let s = start(&mut it, script, no_timeouts()).expect("started");
        let e = err_of(it.request(s, call("ratio"), "a call to 'ratio'", at()));
        assert_eq!(&*e.message, "language 'py' (pid 4242) exited during a call to 'ratio' (exit code 3); see its error output above, if any", "{script}");
        let again = err_of(it.request(s, call("f"), "a call to 'f'", at()));
        assert_eq!(&*again.message, "language 'py' is not running (stopped earlier: exited with code 3 during a call to 'ratio' at main.v2:1); languages are not restarted");
    }
}

static SLEEPY: BuiltinDef = BuiltinDef { name: "sleepy", params: &[], f: sleepy };

fn sleepy(_: &mut Interp, _: Vec<Value>, _: Span) -> Exec<Value> {
    std::thread::sleep(Duration::from_millis(600));
    Ok(Value::Null)
}

#[test]
fn call_timeout_counts_only_the_workers_time() {
    let _serial = crate::engines::process::tests::serial();
    let (mut it, _) = interp();
    let timeouts = Timeouts { startup: Some(Duration::from_secs(30)), call: Some(Duration::from_millis(300)) };
    let s = start(&mut it, "slow", timeouts).expect("started");
    // 600 ms in a V2 callback do not count against the 300 ms limit (8.5).
    let mut frame = call_with(&mut it, s, &func(&SLEEPY));
    frame["target"]["name"] = json!("reverse");
    let r = it.request(s, frame, "a call to 'reverse'", at()).expect("the timer was paused");
    assert!(matches!(r.value, Value::Str(v) if &*v == "done"));
    let started = Instant::now();
    let e = err_of(it.request(s, call("slow"), "a call to 'slow'", at()));
    assert_eq!((&*e.kind, &*e.message), ("TimeoutError", "a call to 'slow' in language 'py' exceeded call_timeout (0.3 s); the language was stopped"));
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    let again = err_of(it.request(s, call("f"), "a call to 'f'", at()));
    assert!(again.message.contains("stopped earlier: exceeded call_timeout (0.3 s)"), "{}", again.message);
}

#[test]
fn startup_timeout() {
    let _serial = crate::engines::process::tests::serial();
    let (mut it, _) = interp();
    let started = Instant::now();
    let e = err_of(start(&mut it, "late", Timeouts { startup: Some(Duration::from_millis(300)), call: None }));
    assert_eq!(&*e.kind, "TimeoutError");
    assert!(e.message.starts_with("language 'py' did not start within 0.3 s ("), "{}", e.message);
    assert!(e.message.ends_with("); raise [lang.py] startup_timeout if it is only slow"), "{}", e.message);
    assert!(started.elapsed() < Duration::from_secs(5));
    // 21.2: killed and Dead; a later use says why (8.2).
    let s = it.sessions.len() - 1;
    let later = err_of(it.request(s, call("f"), "a call to 'f'", at()));
    assert_eq!(
        (&*later.kind, &*later.message),
        ("LangCrashError", "language 'py' is not running (stopped earlier: did not start within 0.3 s); languages are not restarted")
    );
}

#[test]
fn grace_kills_a_worker_that_ignores_bye() {
    let _serial = crate::engines::process::tests::serial();
    let (mut it, _) = interp();
    let s = start(&mut it, "ignore_bye", no_timeouts()).expect("started");
    let started = Instant::now();
    let notes = it.shutdown_sessions();
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(900) && took < Duration::from_secs(5), "{took:?}");
    assert!(matches!(it.sessions[s].state, State::Closed));
    // Round 23, 8.7: the worker the second cut off gets a note, for the end of the run to print.
    assert_eq!(
        notes,
        ["v2: note: Python was still running 1 s after the script ended (a thread or an exit handler that hadn't ended), and was stopped: join it, or wait for it in an exported function"]
    );
}

#[test]
fn a_clean_exit_after_hello_says_it_ended_before_v2_could_talk_to_it() {
    // Review of round 19, 8.4: `conda run` in capture mode writes the program's output, its hello
    // included, only when the program has ended, so "without a word" would be untrue.
    let _serial = crate::engines::process::tests::serial();
    let (mut it, _) = interp();
    let e = err_of(start(&mut it, "hello_exit", no_timeouts()));
    assert_eq!(&*e.kind, "LangCrashError");
    assert!(e.message.starts_with("language 'py' exited during startup (exit code 0); see its error output above, if any; it ended before V2 could talk to it over its standard input and output: a command that runs it through another program must pass them through"), "{}", e.message);
    assert!(!e.message.contains("without a word"), "{}", e.message);
}

#[test]
fn conda_run_without_no_capture_output_is_named() {
    let argv = |words: &[&str]| words.iter().map(OsString::from).collect::<Vec<_>>();
    let general = "; it ended without a word to V2, which talks to the program over its standard input and output: a command that runs it through another program must pass them through";
    let python = "envs/sales/bin/python";
    let conda = format!("{general}; conda run passes them through only with --no-capture-output: add it after run, or name the environment's python ({python} in conda's folder) in [lang.py] program");
    let conda_bin = "/root/miniforge3/bin/conda";
    assert_eq!(wrapper_note("py", &argv(&[conda_bin, "run", "-n", "sales", "python"]), false, false), conda);
    assert_eq!(wrapper_note("py", &argv(&[conda_bin, "run", "--name=sales", "python"]), false, false), conda);
    assert_eq!(wrapper_note("py", &argv(&[conda_bin, "run", "--name", "sales", "python"]), false, false), conda);
    // Passed through: only the general part. Not conda run: the same.
    for words in [&[conda_bin, "run", "--no-capture-output", "-n", "sales", "python"][..], &[conda_bin, "run", "--live-stream", "-n", "sales", "python"], &["/usr/bin/env", "python3"], &[conda_bin, "python"]] {
        assert_eq!(wrapper_note("py", &argv(words), false, false), general, "{words:?}");
    }
    // micromamba's run (mamba 2's too) passes them through and has no --no-capture-output: no
    // advice for py (the second review of round 19), but mamba 1 hands run to conda's, so after a
    // failure mamba gets conda's advice for that case (the third).
    let x = "envs/x/bin/python";
    assert_eq!(
        wrapper_note("py", &argv(&["/opt/mamba", "run", "-n", "x", "python"]), false, false),
        format!("{general}; if this is mamba 1, whose run is conda's, it passes them through only with --no-capture-output: add it after run, or name the environment's python ({x} in mamba's folder) in [lang.py] program")
    );
    assert_eq!(wrapper_note("py", &argv(&["/opt/mamba", "run", "--no-capture-output", "-n", "x", "python"]), false, false), general);
    assert_eq!(wrapper_note("py", &argv(&["micromamba", "run", "-p", "/envs/x", "python"]), false, false), general);
    // Its hello came (capture mode writes it when the program has ended): not "without a word".
    let held = "; it ended before V2 could talk to it over its standard input and output: a command that runs it through another program must pass them through";
    assert_eq!(wrapper_note("py", &argv(&["/usr/bin/env", "python3"]), false, true), held);
    assert!(wrapper_note("py", &argv(&[conda_bin, "run", "-n", "sales", "python"]), false, true).starts_with(&format!("{held}; conda run passes them")));
    // Review of round 19: js talks over two pipes of its own (V2_VEP_FDS), which conda
    // run closes even with --no-capture-output: only naming the environment's node works.
    let pipes = "; it ended without a word to V2, which talks to the program over two pipes it inherits (named in V2_VEP_FDS): a command that runs it through another program must leave them open";
    let node = format!("{pipes}; conda run closes them, even with --no-capture-output: name the environment's node (envs/web/bin/node in conda's folder) in [lang.js] program");
    for words in [&["/root/miniforge3/bin/conda", "run", "-n", "web", "node"][..], &["/root/miniforge3/bin/conda", "run", "--no-capture-output", "-n", "web", "node"]] {
        assert_eq!(wrapper_note("js", &argv(words), true, false), node, "{words:?}");
    }
    assert_eq!(
        wrapper_note("js", &argv(&["micromamba", "run", "-p", "/envs/web", "node"]), true, false),
        format!("{pipes}; micromamba run closes them: name the environment's node in [lang.js] program")
    );
    // lua has two pipes of its own too, and its environment a lua.
    assert_eq!(
        wrapper_note("lua", &argv(&["conda", "run", "-n", "web", "lua"]), true, false),
        format!("{pipes}; conda run closes them, even with --no-capture-output: name the environment's lua (envs/web/bin/lua in conda's folder) in [lang.lua] program")
    );
    assert_eq!(wrapper_note("js", &argv(&["/usr/local/bin/wrap", "node"]), true, false), pipes);
    assert_eq!(
        wrapper_note("js", &argv(&["/usr/local/bin/wrap", "node"]), true, true),
        "; it ended before V2 could talk to it over two pipes it inherits (named in V2_VEP_FDS): a command that runs it through another program must leave them open"
    );
}

#[test]
fn doctor_names_a_conda_run_that_cant_work() {
    // Review of round 19, 19.2: the run's advice, from the configured command's words alone.
    // py, js, ts (7.2).
    let engine = |at: usize, words: &[&str]| ResolvedEngine {
        spec: builtins().into_iter().nth(at).map(Rc::new).unwrap(),
        argv: words.iter().map(OsString::from).collect(),
        ..(*py()).clone()
    };
    let python = "envs/sales/bin/python";
    assert_eq!(
        conda_run_note(&engine(0, &["conda", "run", "-n", "sales", "python"])).as_deref(),
        Some(&*format!("V2 talks to the program over its standard input and output, and conda run passes them through only with --no-capture-output: add it after run, or name the environment's python ({python} in conda's folder) in [lang.py] program"))
    );
    // micromamba run (and mamba 2's) passes standard input and output through: a working setup,
    // no note (the second review of round 19).
    for words in [&["conda", "run", "--no-capture-output", "-n", "sales", "python"][..], &["python3"], &["/usr/bin/env", "python3"], &["micromamba", "run", "-n", "sales", "python"], &["C:\\mamba\\mamba.exe", "run", "-n", "sales", "python"]] {
        assert_eq!(conda_run_note(&engine(0, words)), None, "{words:?}");
    }
    assert_eq!(
        conda_run_note(&engine(1, &["micromamba", "run", "-n", "web", "node"])).as_deref(),
        Some("V2 talks to the program over two pipes it inherits (named in V2_VEP_FDS), and micromamba run closes them: name the environment's node (envs/web/bin/node in micromamba's folder) in [lang.js] program")
    );
    let node = engine(1, &["conda", "run", "--no-capture-output", "-n", "web", "node"]);
    let js = conda_run_note(&node);
    assert_eq!(js.as_deref(), Some("V2 talks to the program over two pipes it inherits (named in V2_VEP_FDS), and conda run closes them, even with --no-capture-output: name the environment's node (envs/web/bin/node in conda's folder) in [lang.js] program"));
    // ts runs on js's session: js's row has the note.
    assert_eq!(conda_run_note(&engine(2, &["conda", "run", "-n", "web", "node"])), None);
}

#[test]
fn a_spawn_failure_is_engine_not_found_every_time() {
    let (mut it, _) = interp();
    let missing = std::env::temp_dir().join("v2-no-such-dir").join("python.exe");
    let argv = [missing.into_os_string()];
    let e = err_of(it.start_session(py(), &argv, &[], no_timeouts(), at()));
    assert_eq!(&*e.kind, "LangNotFoundError");
    assert!(e.message.starts_with("could not start '"), "{}", e.message);
    let s = it.sessions.len() - 1;
    let again = err_of(it.request(s, call("f"), "a call to 'f'", at()));
    assert_eq!(again.message, e.message);
}

// ---------------------------------------------------------------------------------------------
// Mutation kills

fn js() -> Rc<ResolvedEngine> {
    let spec = builtins().into_iter().nth(1).map(Rc::new).unwrap();
    Rc::new(ResolvedEngine { spec, origin: Origin::Path, argv: vec!["node".into()], version: Some(Version(24, 11, 1)), skipped: Vec::new() })
}

#[test]
fn a_session_a_ts_block_starts_is_held_to_js_minimum() {
    // 8.4: the ts spec has no minimum of its own, so hello is checked against js's.
    let (mut it, _) = interp();
    let ts = builtins().into_iter().nth(2).map(Rc::new).unwrap();
    let engine = Rc::new(ResolvedEngine { spec: ts, origin: Origin::Path, argv: vec!["node".into()], version: Some(Version(24, 11, 1)), skipped: Vec::new() });
    let (s, t) = scripted_engine(&mut it, engine, |mut w| {
        w.send(json!({"t":"hello","vep":1,"version":"23.1.0","pid":7,"caps":[]}));
    });
    let e = err_of(it.handshake(s, at()));
    assert_eq!((&*e.kind, &*e.message), ("LangNotFoundError", "JavaScript 23.1.0 at node is too old (needs 22.13+, not 23.0 or 23.1)"));
    assert!(format!("{:?}", it.sessions[s].state).starts_with("Dead"));
    t.join().unwrap();
}

#[test]
fn init_is_the_project_root_and_the_minimums_hold() {
    let (mut it, _) = interp();
    let (s, t) = scripted(&mut it, |mut w| {
        w.hello("3.10.0"); // the minimum itself is fine (8.4)
        let init = w.recv_t("init");
        let mut keys: Vec<&String> = init.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["argv", "caps", "id", "project_root", "stdin", "t", "terminals"], "init carries the script's path and arguments, the project root, the host's caps, V2's terminals and its stdin (9.3)");
        assert_eq!(init["caps"], json!([]), "this host announces no optional caps yet");
        // Each of V2's stdout and stderr: [columns, rows] when it is a terminal, else null (9.9).
        for (name, fd) in [("stdout", crate::sys::STDOUT), ("stderr", crate::sys::STDERR)] {
            let want = crate::engines::process::terminal_size(fd).map_or(Json::Null, |(c, r)| json!([c, r]));
            assert_eq!(init["terminals"][name], want, "{name}");
        }
        w.ret(&init, Json::Null);
        w.recv_t("bye");
    });
    let (j, tj) = scripted_engine(&mut it, js(), |mut w| {
        w.send(json!({"t":"hello","vep":1,"version":"22.13.0","pid":7,"caps":["modules","handles","reverse"]}));
        let init = w.recv_t("init");
        assert_eq!(init["project_root"], "C:/proj");
        w.ret(&init, Json::Null);
        w.recv_t("bye");
    });
    it.handshake(s, at()).expect("py ready");
    it.handshake(j, at()).expect("js ready");
    it.shutdown_sessions();
    t.join().unwrap();
    tj.join().unwrap();
}

/// The host's end of a pipe that also logs, per session, each `bye` written to it.
struct LogBye {
    name: &'static str,
    log: Rc<RefCell<Vec<&'static str>>>,
    w: std::io::PipeWriter,
}

impl Write for LogBye {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if b.windows(9).any(|x| x == br#""t":"bye""#) {
            self.log.borrow_mut().push(self.name);
        }
        self.w.write(b)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.w.flush()
    }
}

#[test]
fn shutdown_is_newest_first() {
    let (mut it, stdout) = interp();
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut threads = Vec::new();
    for (name, text) in [("older", "a\n"), ("newer", "b\n")] {
        let (host_r, worker_w) = std::io::pipe().unwrap();
        let (worker_r, host_w) = std::io::pipe().unwrap();
        threads.push(std::thread::spawn(move || {
            let mut w = Worker { r: FrameReader::new(worker_r), w: worker_w };
            w.start();
            w.recv_t("bye");
            w.send(json!({"t":"out","stream":"stdout","text":text}));
        }));
        let writer = LogBye { name, log: log.clone(), w: host_w };
        let s = it.attach_session(py(), Box::new(host_r), Box::new(writer), None, no_timeouts());
        it.handshake(s, at()).unwrap();
    }
    it.shutdown_sessions();
    assert_eq!(*log.borrow(), ["newer", "older"], "bye goes newest first (8.7)");
    let out = String::from_utf8_lossy(&stdout.borrow()).into_owned();
    assert!(out.len() == 4 && out.contains("a\n") && out.contains("b\n"), "both drained: {out:?}");
    for t in threads {
        t.join().unwrap();
    }
}

#[test]
fn exit_output_is_kept_next_to_a_worker_that_ignores_bye() {
    let _serial = crate::engines::process::tests::serial();
    // The drain reads every worker at once: one that ignores `bye` cannot block another's
    // exit output behind a full pipe (8.7).
    let (mut it, stdout) = interp();
    start(&mut it, "bye_flood", no_timeouts()).expect("started");
    start(&mut it, "ignore_bye", no_timeouts()).expect("started");
    it.shutdown_sessions();
    assert_eq!(stdout.borrow().len(), 64 * (16 << 10));
}

static REENTER: BuiltinDef = BuiltinDef { name: "reenter", params: &[], f: reenter };
static SWALLOW: BuiltinDef = BuiltinDef { name: "swallow", params: &[], f: swallow };

/// A V2 callback that calls the worker that called it, and lets its error through.
fn reenter(it: &mut Interp, _: Vec<Value>, at: Span) -> Exec<Value> {
    it.request(0, call("inner"), "a call to 'inner'", at).map(|r| r.value)
}

/// The same, but it catches the error.
fn swallow(it: &mut Interp, args: Vec<Value>, at: Span) -> Exec<Value> {
    let _ = reenter(it, args, at);
    Ok(Value::Null)
}

#[test]
fn a_failure_inside_a_callback_reaches_the_outer_call() {
    // The nested request to the same worker breaks the protocol and kills the session; the
    // outer call gets that error, or 8.2's "not running" when V2 code caught it (8.6).
    for (f, kind, message) in [
        (&REENTER, "ProtocolError", "language 'py' broke the protocol: not valid JSON"),
        (&SWALLOW, "LangCrashError", "language 'py' is not running (stopped earlier: broke the protocol); languages are not restarted"),
    ] {
        let (mut it, _) = interp();
        let (s, t) = ready(&mut it, |mut w| {
            let c = w.recv_t("call");
            w.send(json!({"t":"call","id":1,"target":{"fn":c["args"][0]["id"]},"args":[],"kwargs":{}}));
            w.recv_t("call");
            w.raw(b"garbage\n");
            let _ = w.r.read_line();
        });
        let frame = call_with(&mut it, s, &func(f));
        let e = err_of(it.request(s, frame, "a call to 'apply'", at()));
        assert_eq!((&*e.kind, e.message.split(" (expected").next().unwrap()), (kind, message));
        t.join().unwrap();
    }
}

static BIG_FN: BuiltinDef = BuiltinDef { name: "big_fn", params: &[], f: big_fn };

fn big_fn(_: &mut Interp, _: Vec<Value>, _: Span) -> Exec<Value> {
    Ok(Value::list(vec![func(&ADD), Value::str(&"z".repeat(vep::MAX_FRAME))]))
}

#[test]
fn a_reply_too_big_to_send_gives_its_callables_back() {
    // The `fn` tag in a reply that was never sent holds no count (10.1, 11.8).
    let (mut it, _) = interp();
    let (s, t) = ready(&mut it, |mut w| {
        let c = w.recv_t("call");
        w.send(json!({"t":"call","id":1,"target":{"fn":c["args"][0]["id"]},"args":[],"kwargs":{}}));
        assert_eq!(w.recv_t("err")["error"]["type"], "MarshalError");
        w.ret(&c, Json::Null);
        w.recv_t("bye");
    });
    let frame = call_with(&mut it, s, &func(&BIG_FN));
    it.request(s, frame, "a call to 'apply'", at()).unwrap();
    let table = &it.sessions[s].callables;
    assert_eq!((table.count(2), table.count(3)), (1, 0), "big_fn was sent, add never was (1 is init's stdin)");
    it.shutdown_sessions();
    t.join().unwrap();
}

#[test]
fn foreign_errors_keep_their_type_as_foreign_type() {
    let (mut it, _) = interp();
    let (s, t) = ready(&mut it, |mut w| {
        let c = w.recv_t("call");
        w.send(json!({"t":"err","id":c["id"],"error":{"type":"ZeroDivisionError","message":"division by zero","foreign_type":"ZeroDivisionError","trace":[]}}));
        let c = w.recv_t("call");
        w.send(json!({"t":"err","id":c["id"],"error":{"type":"KeyError","message":"'k'","foreign_type":"KeyError","trace":[]}}));
        w.recv_t("bye");
    });
    let e = err_of(it.request(s, call("ratio"), "a call to 'ratio'", at()));
    assert_eq!((&*e.kind, &*e.message, e.foreign_type.as_deref(), e.lang.as_deref()), ("ForeignError", "division by zero", Some("ZeroDivisionError"), Some("py")));
    let e = err_of(it.request(s, call("get"), "a call to 'get'", at()));
    assert_eq!((&*e.kind, e.foreign_type.as_deref(), e.lang.as_deref()), ("ForeignError", Some("KeyError"), Some("py")));
    it.shutdown_sessions();
    t.join().unwrap();
}

#[test]
fn a_worker_reports_only_9_6s_kinds() {
    // 9.6: an adapter's own kinds keep their type; a host-only kind is a foreign exception's
    // name, so a worker can't make V2 exit 3 or claim a build or FFI failure. VEP/1 is frozen:
    // the wire's MarshalError is V2's ConvertError, and ConvertError on the wire is no kind (11.5).
    let kinds = [
        ("ForeignError", "ForeignError"),
        ("ImportError", "ImportError"),
        ("NameError", "NameError"),
        ("ArityError", "ForeignError"),
        ("ValueError", "ValueError"),
        ("MarshalError", "ConvertError"),
        ("ConvertError", "ForeignError"),
        ("ProtocolError", "ProtocolError"),
        ("Error", "Error"),
        ("LangNotFoundError", "ForeignError"),
        ("LangCrashError", "ForeignError"),
        ("TimeoutError", "ForeignError"),
        ("UnknownLangError", "ForeignError"),
        ("EngineNameConflict", "ForeignError"),
        ("BuildError", "ForeignError"),
        ("LibraryError", "ForeignError"),
        ("ExitError", "ForeignError"),
        ("FFISymbolError", "ForeignError"),
        ("FFIValueError", "ForeignError"),
        ("TypeError", "ForeignError"),
    ];
    let (mut it, _) = interp();
    let (s, t) = ready(&mut it, move |mut w| {
        for (sent, _) in kinds {
            let c = w.recv_t("call");
            w.send(json!({"t":"err","id":c["id"],"error":{"type":sent,"message":"m","foreign_type":null,"trace":[]}}));
        }
        w.recv_t("bye");
    });
    for (sent, kind) in kinds {
        let e = err_of(it.request(s, call("f"), "a call to 'f'", at()));
        let foreign_type = (kind == "ForeignError" && sent != "ForeignError").then_some(sent);
        assert_eq!((&*e.kind, e.foreign_type.as_deref()), (kind, foreign_type), "{sent}");
    }
    it.shutdown_sessions();
    t.join().unwrap();
}

#[test]
fn a_line_over_64_mib_after_hello() {
    let (mut it, _) = interp();
    let (s, t) = ready(&mut it, |mut w| {
        w.recv_t("call");
        let mut big = vec![b'x'; vep::MAX_FRAME + 1];
        big.push(b'\n');
        let _ = w.w.write_all(&big); // the host stops reading once the line passes the limit
    });
    let e = err_of(it.request(s, call("f"), "a call to 'f'", at()));
    assert_eq!((&*e.kind, &*e.message), ("ProtocolError", "frame from language 'py' exceeds 64 MiB"));
    let again = err_of(it.request(s, call("f"), "a call to 'f'", at()));
    assert_eq!(&*again.message, "language 'py' is not running (stopped earlier: broke the protocol); languages are not restarted");
    t.join().unwrap();
}

static BIG: BuiltinDef = BuiltinDef { name: "big", params: &[], f: big };

fn big(_: &mut Interp, _: Vec<Value>, _: Span) -> Exec<Value> {
    Ok(Value::str(&"z".repeat(vep::MAX_FRAME)))
}

#[test]
fn a_callback_result_too_big_is_an_err_to_the_worker() {
    let (mut it, _) = interp();
    let (s, t) = ready(&mut it, |mut w| {
        let c = w.recv_t("call");
        w.send(json!({"t":"call","id":1,"target":{"fn":c["args"][0]["id"]},"args":[],"kwargs":{}}));
        let r = w.recv_t("err");
        assert_eq!(r["error"]["type"], "MarshalError");
        assert_eq!(r["error"]["message"], "value too large to send to language 'py' (65 MiB, limit 64 MiB)");
        w.ret(&c, json!("still usable"));
        w.recv_t("bye");
    });
    let frame = call_with(&mut it, s, &func(&BIG));
    let r = it.request(s, frame, "a call to 'apply'", at()).expect("the session survives");
    assert!(matches!(r.value, Value::Str(v) if &*v == "still usable"));
    it.shutdown_sessions();
    t.join().unwrap();
}

static NEST: BuiltinDef = BuiltinDef { name: "nest", params: &[], f: nest };

/// A V2 callback that calls back into the worker that called it.
fn nest(it: &mut Interp, _: Vec<Value>, at: Span) -> Exec<Value> {
    match it.request(0, call("inner"), "a call to 'inner'", at) {
        Err(Flow::Error(e)) => Ok(Value::str(&e.kind)),
        Ok(_) => Ok(Value::str("no limit")),
        Err(f) => Err(f),
    }
}

#[test]
fn a_served_call_counts_as_a_crossing() {
    let (mut it, _) = interp();
    let (s, t) = ready(&mut it, |mut w| {
        let c = w.recv_t("call");
        // Crossing 63 is the host's call, 64 this callback: its own call out would be the 65th.
        w.send(json!({"t":"call","id":1,"target":{"fn":c["args"][0]["id"]},"args":[],"kwargs":{}}));
        let r = w.recv_t("ret");
        assert_eq!(r["value"], "RecursionError");
        w.ret(&c, Json::Null);
        w.recv_t("bye");
    });
    let frame = call_with(&mut it, s, &func(&NEST));
    it.xdepth = MAX_XDEPTH - 2;
    it.request(s, frame, "a call to 'apply'", at()).unwrap();
    it.xdepth = 0;
    it.shutdown_sessions();
    t.join().unwrap();
}

#[test]
fn an_init_err_of_any_type_kills_the_worker() {
    // 8.4: `init` answered with `err` -> kill, LangCrashError "failed to start", whatever its type.
    let (mut it, _) = interp();
    let (s, t) = scripted(&mut it, |mut w| {
        w.hello("3.12.1");
        let init = w.recv_t("init");
        w.send(json!({"t":"err","id":init["id"],"error":{"type":"ProtocolError","message":"no init here","trace":[]}}));
        let _ = w.r.read_line();
    });
    let e = err_of(it.handshake(s, at()));
    let state = format!("{:?}", it.sessions[s].state);
    assert_eq!((&*e.kind, &*e.message, state.starts_with("Dead")), ("LangCrashError", "language 'py' failed to start: no init here", true), "{state}");
    t.join().unwrap();
}

#[test]
fn a_death_while_idle_is_noticed_at_the_next_use() {
    let _serial = crate::engines::process::tests::serial();
    let (mut it, _) = interp();
    let s = start(&mut it, "idle_exit", no_timeouts()).expect("started");
    let deadline = Instant::now() + Duration::from_secs(10);
    while it.sessions[s].child.as_ref().and_then(ChildProc::exited).is_none() {
        assert!(Instant::now() < deadline, "the worker did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
    let e = err_of(it.request(s, call("f"), "a call to 'f'", at()));
    assert_eq!((&*e.kind, &*e.message), ("LangCrashError", "language 'py' exited while idle (exit code 5)"));
    let again = err_of(it.request(s, call("f"), "a call to 'f'", at()));
    assert_eq!(&*again.message, "language 'py' is not running (stopped earlier: exited with code 5 at main.v2:1); languages are not restarted");
}

#[test]
fn the_timer_runs_again_after_a_reverse_call() {
    let _serial = crate::engines::process::tests::serial();
    let (mut it, _) = interp();
    let timeouts = Timeouts { startup: Some(Duration::from_secs(30)), call: Some(Duration::from_millis(300)) };
    let s = start(&mut it, "hang_after_reverse", timeouts).expect("started");
    let frame = call_with(&mut it, s, &func(&SLEEPY));
    let started = Instant::now();
    let e = err_of(it.request(s, frame, "a call to 'reverse'", at()));
    assert_eq!((&*e.kind, &*e.message), ("TimeoutError", "a call to 'reverse' in language 'py' exceeded call_timeout (0.3 s); the language was stopped"));
    assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
}

/// 8.7: workers whose output has ended may go on until their second is over too, the same one for all.
#[test]
fn workers_whose_output_ended_have_their_second_too() {
    let _serial = crate::engines::process::tests::serial();
    for (scripts, least, notes) in [(&["closes_slowly"][..], 250, 0), (&["closes_slowly", "closes_and_stays", "closes_and_stays", "closes_slowly"], 900, 2)] {
        let (mut it, _) = interp();
        for script in scripts {
            start(&mut it, script, no_timeouts()).expect("started");
        }
        let started = Instant::now();
        assert_eq!(it.shutdown_sessions().len(), notes, "{scripts:?}");
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(least) && took < Duration::from_millis(1700), "{scripts:?}: {took:?}");
    }
}

#[test]
fn the_grace_is_shared() {
    let _serial = crate::engines::process::tests::serial();
    let (mut it, _) = interp();
    start(&mut it, "ignore_bye", no_timeouts()).expect("started");
    // A js session second, its worker the same script, which speaks on stdin and stdout and
    // says it is Python 3.12.
    let mut js = builtins().into_iter().nth(1).unwrap();
    js.protocol_fds = false;
    js.min_version = None;
    let (argv, env) = worker("ignore_bye");
    let engine = ResolvedEngine { spec: Rc::new(js), argv: argv.clone(), ..(*py()).clone() };
    it.start_session(Rc::new(engine), &argv, &env, no_timeouts(), at()).expect("started");
    let started = Instant::now();
    let notes = it.shutdown_sessions();
    let took = started.elapsed();
    assert!(took < Duration::from_millis(1700), "one shared 1 s grace (8.7): {took:?}");
    // Round 23's review: a note each, in the order the engines started.
    assert_eq!(
        notes,
        [
            "v2: note: Python was still running 1 s after the script ended (a thread or an exit handler that hadn't ended), and was stopped: join it, or wait for it in an exported function",
            "v2: note: JavaScript was still running 1 s after the script ended (a timer, a server or a child process), and was stopped: wait for it in an exported async function",
        ]
    );
}

#[test]
fn signal_phrase() {
    assert_eq!(exit_phrase(Some(&ExitInfo { code: None, signal: Some(9) })), "was killed by signal 9 (SIGKILL)");
}

/// A host process for `noise_before_hello_reaches_stderr`: does nothing unless `V2_HOST`.
#[test]
fn host_main() {
    if std::env::var_os("V2_HOST").is_none() {
        return;
    }
    let (mut it, _) = interp();
    let (s, t) = scripted(&mut it, |mut w| {
        w.raw(b"preload noise 7b1e\n");
        w.raw(b"no newline 7b1e");
        w.start();
        w.recv_t("bye");
    });
    it.handshake(s, at()).unwrap();
    it.shutdown_sessions();
    t.join().unwrap();
}

#[test]
fn noise_before_hello_reaches_stderr() {
    let exe = std::env::current_exe().unwrap();
    let out = std::process::Command::new(exe)
        .args(["--exact", "engines::session::tests::host_main", "--nocapture", "--test-threads=1"])
        .env("V2_HOST", "1")
        .output()
        .unwrap();
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("preload noise 7b1e\n") && err.contains("no newline 7b1e\n"), "{err}");
}

#[test]
fn a_handshake_at_depth_64_leaves_no_ready_session() {
    // The init request is the 65th crossing: RecursionError, but the worker never got init.
    let (mut it, _) = interp();
    let (s, _t) = scripted(&mut it, |mut w| {
        w.hello("3.12.1");
        let _ = w.r.read_line();
    });
    it.xdepth = MAX_XDEPTH;
    let e = err_of(it.handshake(s, at()));
    it.xdepth = 0;
    let state = format!("{:?}", it.sessions[s].state);
    assert_eq!((&*e.kind, state.starts_with("Dead")), ("RecursionError", true), "{state}");
}

#[test]
fn a_dict_key_holding_a_handle_wins_over_the_dict_methods() {
    // INTERNALS 5.5, DOCS 3.6 and 3.10: a module that re-exports a foreign function value
    // (`let keys = pymod.keys`) is called through its key, even when a dict method has that name:
    // the worker gets `call {h}` (11.3). Before the fix `d.keys()` silently ran the dict method.
    let (mut it, _) = interp();
    let (s, t) = ready(&mut it, |mut w| {
        let c = w.recv_t("call");
        assert_eq!(c["target"], json!({"h": 1}));
        w.ret(&c, json!("the foreign keys"));
        w.recv_t("bye");
    });
    let env = crate::runtime::env::new_frame(&Rc::new(std::iter::once("d".into()).collect()), None);
    let releases = it.sessions[s].releases.clone();
    // A function arrives callable (the `h` tag's `callable`, 11.1); other handles are data (DOCS 3.6).
    let h = Value::Handle(Rc::new(crate::engines::handles::HandleRef::new(s, "py".into(), 1, "function".into(), releases).with_callable(true)));
    let d = Value::dict([("keys".into(), h)].into_iter().collect());
    crate::runtime::env::declare(&env, "d".into(), d, false);
    let prog = crate::syntax::parser::parse_str("d.keys()").unwrap();
    let crate::syntax::ast::StmtKind::Expr(e) = &prog[0].kind else { panic!("expression") };
    let Ok(Value::Str(r)) = it.eval(e, &env) else { panic!("the dict method ran") };
    assert_eq!(&*r, "the foreign keys");
    it.shutdown_sessions();
    t.join().unwrap();
}

#[test]
fn a_worker_without_modules_is_sent_no_module_frame() {
    // 13.5, 17.5: the host raises before sending anything; the worker sees only init and bye.
    let (mut it, _) = interp();
    let (s, t) = scripted(&mut it, |mut w| {
        w.send(json!({"t":"hello","vep":1,"version":"3.12.1","pid":1,"caps":["handles","kwargs","reverse"]}));
        let init = w.recv_t("init");
        w.send(json!({"t":"ret","id":init["id"],"value":null}));
        w.recv_t("bye");
    });
    it.handshake(s, at()).unwrap();
    let file = it.sm.add(PathBuf::from("C:/proj/mods.v2"), "mods.v2".into(), "import { mean } from py.statistics\n");
    let toks = crate::syntax::lexer::lex(&it.sm, file).unwrap();
    let program = crate::syntax::parser::parse_program(&it.sm, toks).unwrap();
    let e = err_of(it.run(file, &program));
    assert_eq!((&*e.kind, &*e.message), ("ImportError", "language 'py' cannot import packages"));
    it.shutdown_sessions();
    t.join().unwrap();
}

#[test]
fn a_session_that_failed_to_start_reports_its_own_error_first() {
    // 8.2: a dead session's caps say nothing; a module import or a call with a function arg
    // raises its stored LangNotFoundError, not 'cannot import packages' or a reverse-cap ConvertError.
    let (mut it, _) = interp();
    let (s, t) = scripted(&mut it, |mut w| {
        w.send(json!({"t":"hello","vep":1,"version":"3.9.0","pid":7,"caps":ALL_CAPS}));
    });
    assert_eq!(&*err_of(it.handshake(s, at())).kind, "LangNotFoundError");
    t.join().unwrap();
    let file = it.sm.add(PathBuf::from("C:/proj/mods.v2"), "mods.v2".into(), "import { mean } from py.statistics\n");
    let toks = crate::syntax::lexer::lex(&it.sm, file).unwrap();
    let program = crate::syntax::parser::parse_program(&it.sm, toks).unwrap();
    let e = err_of(it.run(file, &program));
    assert_eq!((&*e.kind, e.message.contains("too old")), ("LangNotFoundError", true), "{}", e.message);
    let proxy = Value::func(Callable::Proxy { session: s, unit: "0:0".into(), name: "f".into() });
    let e = err_of(it.call_value(&proxy, vec![func(&ADD)], Vec::new(), at()));
    assert_eq!(&*e.kind, "LangNotFoundError", "{}", e.message);
}

#[test]
fn a_workers_last_second_doesnt_count_its_waits_for_a_cpu() {
    // INTERNALS 8.7. Each case: what its threads do in every 100 ms after `bye`, as (ran, waited in
    // ms, ready to run at the look), and when its second is over.
    let over_after = |threads: &[(u64, u64, bool)]| {
        let ms = Duration::from_millis;
        let at = |looks: u64| -> process::Threads {
            // What it did before `bye` counts for nothing.
            threads.iter().enumerate().map(|(i, &(ran, waited, ready))| (i.to_string().into(), process::ThreadTimes { ran: ms(5000 + ran * looks), waited: ms(3000 + waited * looks), ready })).collect()
        };
        let mut e = Ending { id: 0, threads: at(0), time: Duration::ZERO, waited: Duration::ZERO, ran: Duration::ZERO };
        (1..=100).find(|&looks| {
            e.look(at(looks), ms(100));
            e.used() >= GRACE
        }).map(|looks| looks * 100)
    };
    // Asleep; a loop with a CPU of its own; a timer at work at every look.
    assert_eq!(over_after(&[(0, 0, false)]), Some(1000));
    assert_eq!(over_after(&[(100, 0, true)]), Some(1000));
    assert_eq!(over_after(&[(30, 0, true)]), Some(1000));
    // A loop that has half of a CPU, and one that has a tenth.
    assert_eq!(over_after(&[(50, 50, true)]), Some(2000));
    assert_eq!(over_after(&[(10, 90, true)]), Some(10000));
    // Ready to run and given no CPU: a wait that hasn't ended isn't in the kernel's count yet.
    assert_eq!(over_after(&[(0, 0, true)]), None);
    // Its main thread waits for one that is given none, as Node's does at its end.
    assert_eq!(over_after(&[(0, 0, false), (0, 0, true)]), None);
    // Short work between sleeps, each after a wait, asleep at every look.
    assert_eq!(over_after(&[(10, 60, false)]), Some(2500));
    // Four loops with a CPU each, and on two CPUs, where they wait for each other.
    assert_eq!(over_after(&[(100, 0, true); 4]), Some(1000));
    assert_eq!(over_after(&[(50, 50, true); 4]), Some(1000));
}
