// V2's JavaScript adapter: the worker side of VEP/1 for js and ts blocks (INTERNALS ch. 9-14,
// 14.4). V2 writes this file into its private run folder and starts it as `node js.js`. Node
// 22.13 is the floor (not 23.0 or 23.1).
'use strict';

// 1. The built-ins the adapter uses, before anything touches process.stdout or process.stdin:
// their getters create libuv handles on the protocol fds (14.4).
const fs = require('fs');
const vm = require('vm');
const path = require('path');
const Module = require('module');
const stream = require('stream');
const { StringDecoder } = require('string_decoder');
const { MAX_STRING_LENGTH } = require('buffer').constants;
const url = require('url');
const util = require('util');
const child_process = require('child_process');
const tty = require('tty');

// V8's collector, got at its first use. Not at the start: loading v8 takes 1.6 ms, and while a flag differs from what Node was
// built with, V8 refuses Node's own compiled code, so each built-in a block requires would take 2 ms more.
const { runInNewContext } = vm;
let gc = () => {
  gc = runInNewContext('globalThis.gc'); // there already under node --expose-gc
  if (!gc) {
    const v8 = process.getBuiltinModule('v8');
    v8.setFlagsFromString('--expose-gc');
    gc = runInNewContext('gc');
    v8.setFlagsFromString('--no-expose-gc');
  }
  gc();
};

const VEP = 1;
const LIMIT = 64 * 1024 * 1024; // bytes per frame, both directions (9.1)
const MAX_DEPTH = 256; // nested lists, objects and errors (10.5)
const OUT_CHUNK = 1024 * 1024; // characters per `out` frame, well below LIMIT
const GC_AFTER = 200; // fn stubs made since the last collection that force one at the next idle turn (11.9)
const KINDS = ['ForeignError', 'ImportError', 'NameError', 'ValueError', 'MarshalError', 'ProtocolError', 'Error'];
const MAX_CAUSES = 8; // chained causes sent (9.6)
const ADAPTER = __filename;

// The protocol's own channel: frames go out only through the original fs.writeSync and come in
// through fs.readSync, on fds 0 and 1, or the two V2 names in V2_VEP_FDS (then fd 0 is V2's
// stdin and fd 1 stderr, 9.9); everything else that reaches fds 0-2 is wrapped below.
const rawWriteSync = fs.writeSync;
const rawReadSync = fs.readSync;
const [IN_FD, OUT_FD] = (() => {
  const named = String(process.env.V2_VEP_FDS ?? '').split(',').map(Number);
  delete process.env.V2_VEP_FDS;
  return named.length === 2 && named.every((fd) => Number.isInteger(fd) && fd > 2) ? named : [0, 1];
})();
const rawExit = process.exit.bind(process);

// ---------------------------------------------------------------------------------------------
// Errors

class V2Error extends Error {
  // Raised when a call into V2 fails or is refused (9.6, 9.8, 14.2).
  constructor(type = 'Error', message = '', data = null, lang = null, foreign_type = null) {
    // As for any other error class, new V2Error("text") and new V2Error("text", { cause }) are a message.
    if (arguments.length === 1 || (message && typeof message === 'object')) [type, message] = ['Error', arguments[0]];
    super(message);
    this.name = 'V2Error';
    this.type = type;
    this.data = data;
    this.lang = lang;
    this.foreign_type = foreign_type;
    Object.defineProperty(this, '_v2', { value: null, writable: true, enumerable: false });
  }
}

// A global, so `e instanceof V2Error` works in blocks and in what they require (DOCS 8.4).
Object.defineProperty(globalThis, 'V2Error', { value: V2Error, writable: true, configurable: true, enumerable: false });

// An `err` frame's kind as V2 names it: VEP/1 keeps MarshalError for ConvertError (9.6).
const v2Type = (kind) => (kind === 'MarshalError' ? 'ConvertError' : kind);

class Fail extends Error {
  // A failure the adapter detects itself, sent with its own kind (9.6).
  constructor(kind, message) {
    super(message);
    this.kind = kind;
    this.steps = []; // where inside a value, innermost first (10.5)
    this.located = false;
  }
}

const wellFormed = (s) => (typeof s === 'string' ? s.toWellFormed() : String(s));

function leave() {
  // Exits once everything is written, the exit handlers' output too (9.10); a
  // `process.on('exit')` handler that throws is the user's error, not the adapter's.
  const end = process.reallyExit.bind(process);
  process.reallyExit = (code) => {
    process.reallyExit = end;
    try {
      drainOut(true);
      // Node sets the terminal as it was at Node's start: not where that is, or was, the shell's (it leaves out what is closed).
      if (begunBehind || inBackground()) for (const fd of new Set([0, 1, 2, stdinStream?._handle?.fd ?? 0])) rawCloseSync(fd);
    } catch {}
    end(code);
  };
  try {
    rawExit(0);
  } catch (e) {
    printUnattached("uncaught error in a process 'exit' handler: ", e);
    rawExit(0);
  }
}

function fatal(what) {
  // A line the adapter can't parse, or a reply it isn't waiting for (9.1).
  try {
    rawWriteSync(2, 'v2 js adapter: ' + what + '\n');
  } finally {
    rawExit(2);
  }
}

// ---------------------------------------------------------------------------------------------
// Framing (9.1)

let rbuf = Buffer.alloc(0); // what was read after the frames returned so far
let parts = []; // the current frame's earlier chunks, which hold no line break
let partsLength = 0;
const chunk = Buffer.allocUnsafe(1 << 20);

// The next frame often comes within microseconds: recv waits for it awake for a moment, while that
// pays, reading a non-blocking twin of the protocol pipe (its own open of /proc/self/fd), so a call
// isn't a sleep and a wake-up each time (8.5). If the twin can't be opened, it just blocks. The
// moment is SPIN_ROUNDS reads, about 50 µs: a count, as a block may replace or freeze the clocks
// (fake timers).
const SPIN_ROUNDS = 64;
let late = 0; // how many waits in a row no frame came in time for
const spinFd = (() => {
  try {
    return fs.openSync(`/proc/self/fd/${IN_FD}`, fs.constants.O_RDONLY | fs.constants.O_NONBLOCK);
  } catch {
    return -1;
  }
})();

// Bytes read awake on the twin: a count, 0 at end of input, or -1 when none came in time.
function readAwake() {
  // An empty pipe's EAGAIN is thrown each round: with no stack, unless Error is frozen.
  const limit = Error.stackTraceLimit;
  let cheap = false;
  try {
    Error.stackTraceLimit = 0;
    cheap = true;
  } catch {}
  try {
    for (let round = 0; round < SPIN_ROUNDS; round++) {
      try {
        const n = rawReadSync(spinFd, chunk, 0, chunk.length, null);
        if (round > 0) late = 0;
        return n;
      } catch (e) {
        if (e.code !== 'EAGAIN') return -1;
      }
    }
    late++;
    return -1;
  } finally {
    if (cheap) Error.stackTraceLimit = limit;
  }
}

function recv() {
  // The next frame; exits at end of input. Only new bytes are searched for the line break, and a
  // frame's chunks are joined once, so a large frame costs time in step with its size.
  for (;;) {
    const i = rbuf.indexOf(10);
    if (i >= 0) {
      const head = rbuf.subarray(0, i);
      const bytes = parts.length ? Buffer.concat([...parts, head], partsLength + i) : head;
      parts = [];
      partsLength = 0;
      rbuf = rbuf.subarray(i + 1);
      const line = bytes.toString('utf8');
      let m;
      try {
        m = JSON.parse(line);
      } catch (e) {
        fatal('cannot parse a frame from V2: ' + e.message);
      }
      if (m === null || typeof m !== 'object' || Array.isArray(m) || typeof m.t !== 'string') {
        fatal("a frame from V2 that is not an object with a 't'");
      }
      // With no tag in it, its values are JavaScript's as they are.
      m.plain = !bytes.includes('"$v2"');
      return m;
    }
    if (rbuf.length) {
      parts.push(rbuf);
      partsLength += rbuf.length;
      rbuf = Buffer.alloc(0);
    }
    let n = -1;
    if (spinFd >= 0 && (late < 4 || late % 32 === 0)) n = readAwake();
    else late++;
    if (n < 0) {
      try {
        n = rawReadSync(IN_FD, chunk, 0, chunk.length, null);
      } catch (e) {
        if (e.code === 'EAGAIN') continue;
        n = 0; // EOF
      }
    }
    if (n === 0) leave(); // the host is gone: end of input (9.1)
    rbuf = Buffer.from(chunk.subarray(0, n)); // a copy: `chunk` is read into again
  }
}

class TooBig extends Error {}

class OrderedPairs {
  // A dict whose key order JSON.stringify must not change (to_data of a Map, 11.5).
  constructor(pairs) {
    this.pairs = pairs;
  }
}
let orderedPending = false;

function stringify(v) {
  if (v instanceof OrderedPairs) return '{' + v.pairs.map(([k, x]) => JSON.stringify(k) + ':' + stringify(x)).join(',') + '}';
  if (Array.isArray(v)) return '[' + v.map((x) => (x === undefined ? 'null' : stringify(x))).join(',') + ']';
  if (v !== null && typeof v === 'object') return '{' + Object.keys(v).map((k) => JSON.stringify(k) + ':' + stringify(v[k])).join(',') + '}';
  return JSON.stringify(v);
}

function writeFrame(obj) {
  let text;
  try {
    text = orderedPending ? stringify(obj) : JSON.stringify(obj);
  } catch (e) {
    if (e instanceof RangeError) throw new TooBig(String(MAX_STRING_LENGTH)); // longer than a JS string
    throw e;
  }
  const data = Buffer.from(text + '\n', 'utf8');
  if (data.length - 1 > LIMIT) throw new TooBig(String(data.length - 1)); // the newline isn't part of the frame
  let off = 0;
  while (off < data.length) {
    try {
      off += rawWriteSync(OUT_FD, data, off, data.length - off);
    } catch (e) {
      if (e.code === 'EAGAIN') continue;
      leave(); // the host is gone: a broken pipe (9.1)
    }
  }
}

// A frame's size as measured, or (`about`) as far as the walk below got before it stopped (9.1).
const tooBigMessage = (n, about = false) => `value too large to send to V2 (${about ? 'about ' : ''}${Math.ceil(n / (1 << 20))} MiB, limit ${LIMIT >> 20} MiB)`;

class Walk extends Set {
  // The containers open on the way down, and the least the frame can come to: a value too big
  // stops here, before the time and memory of encoding all of it (9.1).
  cost = 0;
  hooks = 0; // to_data hooks open on the way down (11.5)

  spend(n) {
    this.cost += n;
    if (this.cost > LIMIT) {
      const f = new Fail('MarshalError', tooBigMessage(this.cost, true));
      f.located = true;
      throw f;
    }
  }
}

class ValueWalk extends Walk {
  // to_data's walk also keeps what a node that can't convert is an item of: the hooks run on the
  // object at level 0 (h.to_dict()...) and the container at level 0 (11.5).
  chain = [];
  base = undefined;
}

// ---------------------------------------------------------------------------------------------
// The request stack (14.2) and output (9.9)

const stack = []; // {kind: 'request'|'waiting', id}
let closing = false;
let outBuf = []; // [stream, text]
let outSize = 0;
const fnReleases = []; // callable ids whose stubs died (11.8)
let pinned = []; // stubs encoded into the frame being built (11.8)
let counted = []; // handle ids whose counts the frame being built added (10.1)

function rollbackCounts(mark = 0) {
  // The counts added since `mark` were for tags that won't be sent (10.1).
  releaseHandles(counted.splice(mark));
}

const active = () => stack.length > 0 || closing;

function drainOut(final = false) {
  let items = outBuf;
  outBuf = [];
  outSize = 0;
  // A high surrogate at the very end may be completed by the next write.
  const last = items[items.length - 1];
  if (!final && last && /[\ud800-\udbff]$/.test(last[1])) {
    items = items.slice(0, -1).concat([[last[0], last[1].slice(0, -1)]]);
    outBuf = [[last[0], last[1].slice(-1)]];
    outSize = 1;
  }
  const merged = [];
  for (const [s, text] of items) {
    if (merged.length && merged[merged.length - 1][0] === s) merged[merged.length - 1][1].push(text);
    else merged.push([s, [text]]);
  }
  for (const [s, parts] of merged) {
    const text = parts.join('').toWellFormed();
    for (let i = 0; i < text.length; ) {
      let j = Math.min(i + OUT_CHUNK, text.length);
      if (j < text.length && (text.charCodeAt(j - 1) & 0xfc00) === 0xd800) j--; // keep a pair whole
      // 'stderr!': text that reports an error no V2 call could raise (9.9).
      if (j > i) writeFrame(s === 'stderr!' ? { t: 'out', stream: 'stderr', text: text.slice(i, j), error: true } : { t: 'out', stream: s, text: text.slice(i, j) });
      i = j;
    }
  }
}

function send(frame) {
  // Buffered output, then queued releases as one frame, then `frame` (14.2). A lone high surrogate
  // a write ended with goes too, as U+FFFD: what a request wrote is out before its reply or call.
  drainOut(true);
  if (fnReleases.length) writeFrame({ t: 'release', fn: fnReleases.splice(0) });
  try {
    writeFrame(frame);
  } catch (e) {
    if (e instanceof TooBig) rollbackCounts();
    throw e;
  } finally {
    pinned = [];
    orderedPending = false;
  }
  counted = [];
}

function writeOut(s, text) {
  // Out at once, as Node's own stdout writes: JS has no flush for a line that doesn't end.
  if (!text) return;
  outBuf.push([s, text]);
  outSize += text.length;
  if (active()) drainOut();
}

// Write callbacks as Node's own streams run them: each in a tick of its own, with the same callback
// again counted into the stream's tick still waiting (`console.log` passes one per line, and a
// tick each would hold a loop's every line in memory until it ends).
function laterFor() {
  let waiting = null;
  return (cb) => {
    if (waiting !== null && waiting.cb === cb) {
      waiting.count += 1;
      return;
    }
    const tick = { cb, count: 1 };
    waiting = tick;
    process.nextTick(() => {
      if (waiting === tick) waiting = null;
      for (let i = 0; i < tick.count; i++) tick.cb(null);
    });
  };
}

// What a write sends, as Node takes it: bytes of any view, and a string in another encoding,
// through the stream's decoder, so a sequence split across writes joins; a UTF-8 string as it
// is, after what the decoder held, which can't join it (as U+FFFD, like any invalid byte).
function chunkText(decoder, data, encoding) {
  if (typeof data === 'string') {
    if (typeof encoding !== 'string' || /^utf-?8$/i.test(encoding)) return decoder.end() + data;
    return decoder.write(Buffer.from(data, encoding));
  }
  if (ArrayBuffer.isView(data)) return decoder.write(Buffer.from(data.buffer, data.byteOffset, data.byteLength));
  if (data === null) throw Object.assign(new TypeError('May not write null values to stream'), { code: 'ERR_STREAM_NULL_VALUES' });
  throw Object.assign(
    new TypeError(`The "chunk" argument must be of type string or an instance of Buffer, TypedArray, or DataView. Received ${typeName(data)}`),
    { code: 'ERR_INVALID_ARG_TYPE' },
  );
}

// A sequence the decoders still hold when a reply goes out is written then, as U+FFFD.
const unfinished = [];
function endUnfinished() {
  for (const end of unfinished) end();
}

function outputStream(name) {
  // process.stdout and process.stderr: text sent as `out` frames in program order (9.9).
  const decoder = new StringDecoder('utf8');
  const later = laterFor();
  unfinished.push(() => writeOut(name, decoder.end()));
  const w = new stream.Writable({
    decodeStrings: false,
    write(data, encoding, cb) {
      writeOut(name, chunkText(decoder, data, encoding));
      cb();
    },
  });
  // Writes complete at once, so they keep their order with frames and with console.log.
  w.write = function (data, encoding, cb) {
    if (typeof encoding === 'function') [cb, encoding] = [encoding, undefined];
    writeOut(name, chunkText(decoder, data, encoding));
    if (typeof cb === 'function') later(cb);
    return true;
  };
  w.isTTY = false;
  w.fd = name === 'stdout' ? 1 : 2;
  return w;
}

const stdoutStream = outputStream('stdout');
const stderrStream = outputStream('stderr');

// Standard input (9.9): V2's input() and every block take what comes next of it. The bytes come from V2, through the
// function that `init` names, and what nobody here has used goes back before each reply and each call into V2.
const NONE = Buffer.alloc(0);
let stdinFn = null;
let held = NONE; // what V2 gave and nobody has used yet
let dry = false; // the reader that `feed` calls is told of the end
const readers = []; // callbacks that wait for input while the event loop goes on
let hungry = false; // process.stdin waits for some
let stdinStream = null;
let over = false; // it had ended when the request that runs began: the next look at it makes a new one
let unrefd = false; // Node wouldn't wait for it
let ownEnds = 0; // its own listeners for the end
const prompts = new Set(); // readline's interfaces over it
let others = null; // how many else take what it reads; null: to be counted
let stopWaiting = () => {};
let ticking = false; // a `feed` is on its way that stopWaiting doesn't call off
let turns = 0;
let told = false; // V2 knows that this waits, and doesn't time it (8.5)
let raw = false; // raw mode is on
let stale = false; // Node takes it for on, and the terminal is as the shell has set it since
let ended = false; // the request that runs has come to the end of the input
let ctrlC = false; // the last key: a process.exit() after it is meant to stop V2
let broken = false; // Ctrl+C has closed a readline while others listen for keys: they say what follows, else V2 stops
let readsOn = null; // a block that isn't done: how many read before it, and what ends its wait
let fails = null; // ends the wait for a request's Promise with an error
let feeding = false; // a reader gets its input, or has thrown at it

// How many read standard input: calls of fs, and process.stdin's readlines, what those are asked, and listeners.
const reads = () => readers.length + (stdinStream && !unrefd && !stdinStream.destroyed && !stdinStream.readableEnded ? prompts.size + asked() + takers(stdinStream) + enders(stdinStream) : 0);

function readOn(before) {
  // Node ends a script when what it started has ended too. So an action block is done when it has read what it wants, as
  // rl.question(q, f) and a 'data' listener do after its code: until they are closed or removed, or the input ends.
  return new Promise((done, failed) => {
    readsOn = { before, done, failed };
  }).finally(() => {
    readsOn = null;
  });
}

function readLess() {
  // In a turn of its own: an error thrown after an rl.close() is still the block's, and another rl made then reads on.
  const { before, done } = readsOn ?? {};
  if (done && reads() <= before) setImmediate(() => reads() <= before && done());
}

function ask(what) {
  told = false;
  return stdinFn ? hostCall(stdinFn, [what], 'stdin') : NONE;
}
// Before raw mode goes on and once it is off: V2 puts the terminal back however this worker or V2 ends (6.5).
const tell = (on) => stdinFn && hostCall(stdinFn, [on], 'stdin');

function more() {
  // Whether there is some to use, waiting for it: not at the end of the input.
  if (!held.length && !dry) {
    rawMode(true);
    held = ask('some');
    readAgain();
  }
  return held.length > 0;
}

// Who waits while V2, or a readSync, has read gets what is left of that first.
const readAgain = () => (hungry || readers.length) && soon();

function soon() {
  // In a turn of its own: what the last bytes led to (a reply, rl.close()) comes before the next ones are taken. That is a
  // turn of the event loop, or, as each line for readline takes one, mostly just of the promises.
  if (ticking) return;
  stopWaiting();
  ticking = held.length > 0 && ++turns % 64 !== 0;
  if (ticking) return void queueMicrotask(feedAfterPromises);
  const turn = setImmediate(feed);
  stopWaiting = () => clearImmediate(turn);
}
const feedAfterPromises = () => process.nextTick(feed);

function feed(atEnd) {
  // The next bytes, or the end, for whoever waits. Between two requests V2 answers nothing: the next one calls soon().
  ticking = false;
  stopWaiting();
  const reader = readers.length ? readers[0] : hungry && fed(stdinStream) ? give : null;
  if (!stack.length) return;
  rawMode(true); // or off, once readline asks no more
  let failed = null;
  if (!reader || held.length || atEnd) {
    if (told) ask(NONE); // the wait is over
    if (!reader) return;
  } else {
    try {
      const b = ask('ready');
      if (b === null) {
        told = true;
        rawMode(true); // (not done above in the terminal's background, where V2 has stopped: it is in front now)
        return void wait();
      }
      held = b;
    } catch (e) {
      failed = e;
    }
  }
  if (reader === give) hungry = false;
  else readers.shift();
  dry = !held.length;
  ended ||= dry;
  feeding = true;
  try {
    reader(failed);
    feeding = false;
  } finally {
    dry = false;
    readAgain();
    readLess();
  }
}

// V2 was in the terminal's background as it started this worker: fd 0 is the null device then, for what a block starts, where V2
// reads the terminal (9.9).
const begunBehind = process.env.V2_BACKGROUND === '1';
delete process.env.V2_BACKGROUND;

function openInput() {
  // What V2 reads, by an open of its own, which doesn't block, so V2's stays as it is.
  const { O_RDONLY, O_NONBLOCK, O_NOCTTY } = fs.constants;
  return fs.openSync(`/proc/${begunBehind ? process.ppid : 'self'}/fd/0`, O_RDONLY | O_NONBLOCK | O_NOCTTY);
}

function wait() {
  // None is there yet: a pipe or a terminal is read meanwhile, and what can't be opened again (a socket, another user's pipe) is
  // asked for until some is there.
  let fd = -1;
  try {
    fd = openInput();
    const s = rawIsatty(fd) ? new tty.ReadStream(fd) : new (require('net').Socket)({ fd, readable: true, writable: false });
    const came = (b) => {
      held = b; // (nothing was: what gets some meanwhile ends this wait)
      feed();
    };
    // (Ctrl+D is an end that is read once.)
    s.on('data', came).on('end', () => feed(true)).on('error', () => feed());
    if (s.isTTY && s._handle.fd !== fd) fs.closeSync(fd); // (Node has opened the terminal once more.)
    stopWaiting = () => s.destroy();
  } catch {
    if (fd >= 0) fs.closeSync(fd);
    const later = setTimeout(feed, 50);
    stopWaiting = () => clearTimeout(later);
  }
}

// How many take what process.stdin reads, and how many wait for its end, besides readline, which does each once. (Its decoder of
// keys stays when it has gone.)
const takers = (r) => (others ??= r.listeners('data').filter((f) => !/'keypress'/.test(f)).length + r.listenerCount('keypress') + r.listenerCount('readable') - prompts.size);
const enders = (r) => r.listenerCount('end') - ownEnds - prompts.size;

// Left flowing without any (`once('data')`), it would drop what it gets, as readline does while it asks for nothing.
const fed = (r) =>
  !r.destroyed && (r.readableFlowing === null || r.listenerCount('readable') > 0 || (r.readableFlowing && (takers(r) > 0 || asked() > 0 || (!prompts.size && enders(r) > 0))));
let question = null; // who waits for the answer to rl.question
const loops = new WeakMap(); // of an interface: its `for await`'s listeners for lines, and how many that waits for
function asked() {
  // How much the interfaces are asked for: by listeners, a loop that hasn't ended, and rl.question.
  let n = 0;
  for (const rl of prompts) {
    const listeners = rl.listeners('line');
    const { own = [], waits } = loops.get(rl) ?? {};
    n += listeners.filter((f) => !own.includes(f)).length + (listeners.includes(own[0]) ? waits : 0) + (!question || question.call(rl) ? 1 : 0);
  }
  return n;
}

function forPrompts() {
  // Readline tells which interfaces are over process.stdin, and when one asks.
  const { prototype } = require('readline').Interface;
  question = Object.getOwnPropertyDescriptor(prototype, '_questionCallback')?.get;
  const both = Object.getPrototypeOf(prototype); // readline/promises has it too
  Object.defineProperty(both, 'input', {
    configurable: true,
    set(value) {
      Object.defineProperty(this, 'input', { value, configurable: true, enumerable: true, writable: true });
      if (!value || value !== stdinStream) return;
      prompts.add(this);
      this.on('newListener', look).on('removeListener', look).once('close', () => {
        prompts.delete(this);
        for (const other of prompts) if (!other.paused) value.resume(); // it has paused process.stdin for all
      });
    },
  });
  for (const name of ['prompt', 'setPrompt']) {
    // (The second is called for a question that is given up.)
    const its = both[name];
    both[name] = function () {
      // What is typed at once when it shows would be shown twice, by the terminal and by readline. (rawMode() asks who
      // listens, which may come after the prompt.)
      if (name === 'prompt' && prompts.has(this) && stack.length && stdinStream.isRaw) stdinStream._handle?.setRawMode(true);
      its.apply(this, arguments);
      if (prompts.has(this)) look();
    };
  }
  const lines = both[Symbol.asyncIterator];
  both[Symbol.asyncIterator] = function () {
    // Node's own takes lines ahead while the loop's body waits, which a `break` would lose.
    const before = this.listeners('line');
    const loop = lines.call(this);
    if (prompts.has(this) && !loops.has(this)) {
      const { next } = loop;
      const its = { waits: 0 };
      loop.next = () => {
        its.waits++;
        readAgain();
        return next.call(loop);
      };
      loops.set(this, its);
      this.on('line', () => (its.waits &&= its.waits - 1));
      its.own = this.listeners('line').filter((f) => !before.includes(f));
    }
    return loop;
  };
}

function look() {
  // Who reads process.stdin may have changed.
  others = null;
  readLess();
  if (hungry) {
    soon();
    if (told && stack.length) ask(NONE); // V2 times what comes after an rl.close()
  }
  others = null; // (a new listener isn't there yet)
}

const interrupt = () => rawKill.call(process, process.ppid, 'SIGINT');

function give(failed) {
  // To process.stdin: the next chunk, and to readline the next line, as it would drop those after the last one asked for.
  const r = stdinStream;
  if (failed) return void r.destroy(failed);
  if (dry) return void r.push(null);
  let chunk = held;
  if (prompts.size) {
    let end = 0;
    while (end < held.length && held[end] !== 10 && held[end] !== 13) end++;
    if (held[end] === 13 && end === held.length - 1 && !r.isTTY) {
      const b = ask('ready') ?? ask(NONE); // its \n, if that is there
      if (b?.length) held = Buffer.concat([held, b]);
    }
    if (held[end] === 13 && held[end + 1] === 10) end++;
    chunk = held.subarray(0, end + 1);
  }
  held = held.subarray(chunk.length);
  ctrlC = r.isTTY && chunk.includes(3);
  const stopped = ctrlC && [...prompts].filter((rl) => !rl.listenerCount('SIGINT'));
  const also = takers(r) > 0;
  try {
    r.push(chunk);
  } catch (e) {
    r.read(0); // a listener's error ends Node, but not this worker: the stream asks for more, as after any chunk
    throw e;
  } finally {
    // Ctrl+C is a key at readline's prompt, which it closes, and a script of Node's ends then: V2 stops, as by any other.
    // Who listens for the keys too (a library's menu) may go on.
    if (stopped && stopped.some((rl) => !prompts.has(rl))) also ? (broken = true) : interrupt();
  }
  if (!r.readableFlowing && !r.readableLength) r.read(0); // a part of a character is no 'readable'
}

function terminal() {
  // Node's stream of the terminal that V2 reads; null when that is none.
  if (rawIsatty(0)) {
    const r = nodeStdin.call(process);
    return r.destroyed ? new tty.ReadStream(0) : r;
  }
  let r = null;
  try {
    const fd = openInput();
    if (rawIsatty(fd)) r = new tty.ReadStream(fd);
    if (r?._handle.fd !== fd) fs.closeSync(fd); // (Node opens a terminal once more.)
  } catch {}
  return r;
}

function inputStream() {
  // process.stdin. On a terminal it is Node's own, for setRawMode and the keys that prompts read; once it has ended, or a
  // `for await` left it, the next block gets a new one.
  if (stdinStream && !over) return stdinStream;
  over = false;
  const read = () => {
    hungry = true;
    soon();
  };
  let r = terminal();
  if (r) {
    r._read = read;
    const set = r._handle.setRawMode;
    raw = stale = false;
    r._handle.setRawMode = (on) => {
      const was = raw;
      const theirs = inBackground(); // the terminal is the shell's
      // Between two requests it is V2's. It goes on once JavaScript reads, then.
      if (on && (theirs || !stack.length)) return 0;
      if (on && !was) tell(true);
      raw = on;
      if (theirs) {
        stale ||= was;
        if (was) tell(false);
        return 0;
      }
      if (stale) set.call(r._handle, (stale = false)); // Node changes nothing twice
      const done = set.call(r._handle, on);
      if (was && !on && stack.length) {
        tell(false);
        // What came in raw mode is there at once now, and its Enter is a \r, which ends no line for others.
        const b = ask('ready') ?? ask(NONE);
        if (b?.length) held = Buffer.concat([held, b]);
        readAgain();
      }
      return done;
    };
  } else {
    r = new stream.Readable({ highWaterMark: 0, read });
    r.isTTY = false;
  }
  r.fd = 0;
  for (const name of ['ref', 'unref']) {
    r[name] = () => {
      unrefd = name === 'unref';
      readLess();
      return r;
    };
  }
  const hear = () => {
    ownEnds = r.listenerCount('end');
    for (const event of ['newListener', 'removeListener', 'resume', 'pause', 'close']) r.on(event, look);
  };
  hear();
  for (const name of ['removeListener', 'off']) {
    // (Older versions of Node, 22.13 and 24.0 among them, have no event for it when a stream's only listener goes.)
    const its = r[name];
    r[name] = (...what) => {
      its.apply(r, what);
      look();
      return r;
    };
  }
  const { removeAllListeners } = r;
  r.removeAllListeners = (...names) => {
    removeAllListeners.apply(r, names);
    if (!names.length) hear();
    look();
    return r;
  };
  if (question === null) forPrompts();
  prompts.clear();
  hungry = unrefd = false;
  others = null;
  return (stdinStream = r);
}

let v2Stat = null;
function inBackground() {
  // Whether V2 is (Ctrl+Z, then bg): the terminal is the shell's then, and this process, in a session of its own, wouldn't be
  // stopped for changing it, as Node is.
  const b = Buffer.alloc(512);
  try {
    v2Stat ??= fs.openSync(`/proc/${process.ppid}/stat`);
    const [, , group, , , front] = b.latin1Slice(0, rawReadSync(v2Stat, b, 0, 512, 0)).replace(/^.*\) /s, '').split(' ');
    return front !== '-1' && front !== group;
  } catch {
    return false;
  }
}

// In raw mode, which readline sets while it is open, Enter ends no line and Ctrl+C stops nothing: it is on only while JavaScript
// reads, and for readline only while that asks.
const rawMode = (on) => stdinStream?.isRaw && stdinStream._handle?.setRawMode(on && (!prompts.size || fed(stdinStream)));

function giveBack() {
  rawMode(false);
  if (raw) tell((raw = false)); // its stream was closed, which ended it
  const rest = [];
  const r = stdinStream;
  if (r !== null && r.readableLength > 0) {
    r.emit = () => false; // what goes back is no 'data'
    for (let b; r.readableLength > 0 && (b = r.read()) !== null; ) rest.push(typeof b === 'string' ? Buffer.from(b, r.readableEncoding) : b);
    delete r.emit;
  }
  const decoder = r?._readableState.decoder; // setEncoding's, which keeps the start of a character that its chunk cut
  if (decoder?.lastNeed) {
    rest.push(Buffer.from(decoder.lastChar.subarray(0, decoder.lastTotal - decoder.lastNeed)));
    decoder.end();
  }
  if (held.length) rest.push(held);
  if (!rest.length) return;
  held = NONE;
  const back = Buffer.concat(rest);
  if (r?.isTTY) for (let i = 0; (i = back.indexOf(13, i)) >= 0; ) back[i] = 10; // Enter in raw mode
  const frame = [pinned, counted]; // of the reply that is made already
  ask(back);
  [pinned, counted] = frame;
}

// 2. Stdio exactly as 9.9: the getters, fs on fds 0-2, child_process stdio.
Object.defineProperty(process, 'stdout', { configurable: true, enumerable: true, get: () => stdoutStream });
Object.defineProperty(process, 'stderr', { configurable: true, enumerable: true, get: () => stderrStream });
// Node's `console` binds to process.stdout at its first use, which a preload (NODE_OPTIONS
// --require) may already have made: its streams are set to these, so it stays the one
// `require('console')` gives, and a method a preload took for itself follows. Its `trace` shows
// the frames 12.6 keeps.
console._stdout = stdoutStream;
console._stderr = stderrStream;
function trace(...data) {
  // Through `error`, as Node's does: its group indent, and an `error` the program replaced.
  const here = { message: util.format(...data) };
  Error.captureStackTrace(here, trace);
  const lines = [here.message ? `Trace: ${here.message}` : 'Trace'];
  for (const f of frames(here)) lines.push(`    at ${f.func ? `${f.func} (${f.file}:${f.line})` : `${f.file}:${f.line}`}`);
  (this ?? console).error(lines.join('\n'));
}
console.Console.prototype.trace = trace; // consoles a program makes
console.trace = trace.bind(console);
const nodeStdin = Object.getOwnPropertyDescriptor(process, 'stdin').get;
Object.defineProperty(process, 'stdin', { configurable: true, enumerable: true, get: inputStream });

const textOf = (buffer, offset, length) => {
  if (typeof buffer === 'string') return buffer;
  const b = Buffer.from(buffer.buffer ?? buffer, buffer.byteOffset ?? 0, buffer.byteLength ?? buffer.length);
  const start = typeof offset === 'number' ? offset : 0;
  const end = typeof length === 'number' ? start + length : b.length;
  return b.subarray(start, end).toString('utf8');
};
fs.writeSync = function (fd, buffer, offset, length, position) {
  if (fd === 1 || fd === 2) {
    const text = textOf(buffer, offset, length);
    writeOut(fd === 1 ? 'stdout' : 'stderr', text);
    return typeof buffer === 'string' ? Buffer.byteLength(buffer, typeof offset === 'string' ? offset : 'utf8') : (typeof length === 'number' ? length : buffer.byteLength - (offset || 0));
  }
  return rawWriteSync.apply(fs, arguments);
};
// Each of these has a wrapper of its own: Node's fast paths call its native binding directly, past the others.
const isOutFd = (fd) => fd === 1 || fd === 2;
const dataText = (data, options) => {
  if (typeof data === 'string') return data;
  const enc = typeof options === 'string' ? options : options && options.encoding;
  if (Buffer.isBuffer(data) || ArrayBuffer.isView(data)) return textOf(data);
  return enc ? Buffer.from(String(data), enc).toString('utf8') : String(data);
};
const isStdin = (file) => file === 0 || file === '/dev/stdin';
// A stream over 0 closes it at its end: the next file opened would be 0, and be read as standard input.
const { close: rawClose, closeSync: rawCloseSync } = fs;
fs.closeSync = (fd) => (fd === 0 ? undefined : rawCloseSync(fd));
fs.close = (fd, ...cb) => (fd === 0 ? void (cb[0] && process.nextTick(cb[0], null)) : rawClose(fd, ...cb));
const decodedAs = (data, options) => {
  const enc = typeof options === 'string' ? options : options?.encoding;
  return enc && enc !== 'buffer' ? data.toString(enc) : data;
};
function readInto(views) {
  // As one read(2): what is there, once there is some; 0 bytes at the end.
  let n = 0;
  if (more()) {
    for (const v of views) {
      const k = held.copy(Buffer.from(v.buffer, v.byteOffset, v.byteLength));
      held = held.subarray(k);
      n += k;
    }
  }
  return n;
}
// (A position is one in a file.)
const nextOf = (fd, position) => fd === 0 && !(typeof position !== 'object' && position >= 0);
fs.readSync = function (fd, buffer, offset, length, position) {
  if (offset !== null && typeof offset === 'object') ({ offset, length, position } = offset);
  if (!nextOf(fd, position)) return rawReadSync.apply(fs, arguments);
  offset ??= 0;
  return readInto([Buffer.from(buffer.buffer, buffer.byteOffset, buffer.byteLength).subarray(offset, offset + (length ?? buffer.byteLength))]);
};
const rawReadvSync = fs.readvSync;
fs.readvSync = function (fd, buffers, position) {
  return nextOf(fd, position) ? readInto(buffers) : rawReadvSync.apply(fs, arguments);
};
const rawReadFileSync = fs.readFileSync;
fs.readFileSync = function (file, options) {
  if (!isStdin(file)) return rawReadFileSync.apply(fs, arguments);
  const all = [];
  for (; more(); held = NONE) all.push(held);
  return decodedAs(Buffer.concat(all), options);
};
for (const name of ['read', 'readv']) {
  const raw = fs[name];
  fs[name] = function (fd, ...rest) {
    if (fd !== 0) return raw.call(fs, fd, ...rest);
    const cb = rest.pop();
    // read(fd, cb) and read(fd, options, cb) too.
    if (name === 'read' && !ArrayBuffer.isView(rest[0])) rest = [rest[0]?.buffer ?? Buffer.alloc(16384), rest[0]];
    readers.push((e) => {
      let n = 0;
      try {
        if (!e) n = fs[name + 'Sync'](0, ...rest);
      } catch (e2) {
        e = e2;
      }
      cb(e, n, rest[0]);
    });
    soon();
  };
  for (const key of Object.getOwnPropertySymbols(raw)) fs[name][key] = raw[key]; // what util.promisify looks for
}
const rawReadFile = fs.readFile;
fs.readFile = function (file, options, cb = options) {
  if (!isStdin(file)) return rawReadFile.apply(fs, arguments);
  const all = [];
  const next = (e) => {
    if (e) return void cb(e);
    if (dry) return void cb(null, decodedAs(Buffer.concat(all), options));
    all.push(held);
    held = NONE;
    readers.unshift(next);
  };
  readers.push(next);
  soon();
};
for (const name of ['writeFileSync', 'appendFileSync']) {
  const raw = fs[name];
  fs[name] = function (fd, data, options) {
    if (isOutFd(fd)) return void writeOut(fd === 1 ? 'stdout' : 'stderr', dataText(data, options));
    return raw.apply(fs, arguments);
  };
}
for (const name of ['writeFile', 'appendFile']) {
  const raw = fs[name];
  fs[name] = function (fd, data, ...rest) {
    if (isOutFd(fd)) {
      writeOut(fd === 1 ? 'stdout' : 'stderr', dataText(data, typeof rest[0] === 'function' ? undefined : rest[0]));
      const cb = rest.findLast((a) => typeof a === 'function');
      if (cb) process.nextTick(cb, null);
      return;
    }
    return raw.call(fs, fd, data, ...rest);
  };
}
const rawWritevSync = fs.writevSync;
fs.writevSync = function (fd, buffers, position) {
  if (isOutFd(fd)) {
    const text = buffers.map((b) => textOf(b)).join('');
    writeOut(fd === 1 ? 'stdout' : 'stderr', text);
    return buffers.reduce((n, b) => n + b.byteLength, 0);
  }
  return rawWritevSync.apply(fs, arguments);
};
for (const name of ['write', 'writev']) {
  const raw = fs[name];
  fs[name] = function (fd, data, ...rest) {
    if (!isOutFd(fd)) return raw.call(fs, fd, data, ...rest);
    const cb = rest.findLast((a) => typeof a === 'function');
    try {
      const n = fs[name + 'Sync'](fd, data, ...rest.filter((a) => typeof a !== 'function'));
      if (cb) process.nextTick(cb, null, n, data);
    } catch (e) {
      if (cb) process.nextTick(cb, e);
    }
  };
}

// Children never inherit fd 1, nor the protocol: their stdout goes to stderr, and stdin is V2's.
function rewriteStdio(options, fork) {
  const o = options && typeof options === 'object' ? { ...options } : {};
  let stdio = o.stdio;
  // fork's own default: the parent's fds plus an IPC channel, unless `silent`.
  if (stdio === undefined && fork) stdio = o.silent ? ['pipe', 'pipe', 'pipe', 'ipc'] : ['inherit', 'inherit', 'inherit', 'ipc'];
  if (typeof stdio === 'string') stdio = [stdio, stdio, stdio];
  if (Array.isArray(stdio)) {
    stdio = stdio.map((x, i) => {
      const fd = x === 'inherit' ? i : x === stdinStream && x ? 0 : x === process.stdout ? 1 : x === process.stderr ? 2 : x;
      return fd === IN_FD ? 'ignore' : fd === 1 ? 2 : fd;
    });
    if (fork && !stdio.includes('ipc')) stdio.push('ipc');
    o.stdio = stdio;
  }
  return o;
}
function withOptions(fn, at, fork) {
  // `at`: the index of the options argument when every optional argument is given.
  const wrapped = function (...args) {
    let i = args.findIndex((a, k) => k > 0 && a && typeof a === 'object' && !Array.isArray(a));
    if (i < 0) {
      const cb = args.findIndex((a) => typeof a === 'function');
      i = Math.min(at, cb >= 0 ? cb : args.length);
      while (args.length < i) args.push(undefined);
      args.splice(i, 0, {});
    }
    args[i] = rewriteStdio(args[i], fork);
    return fn.apply(this, args);
  };
  for (const key of Reflect.ownKeys(fn)) {
    if (key === 'length' || key === 'name' || key === 'prototype') continue;
    Object.defineProperty(wrapped, key, Object.getOwnPropertyDescriptor(fn, key));
  }
  Object.defineProperty(wrapped, 'name', { value: fn.name });
  return wrapped;
}
for (const [name, at] of [['spawn', 2], ['spawnSync', 2], ['execFile', 2], ['execFileSync', 2], ['fork', 2], ['exec', 1], ['execSync', 1]]) {
  child_process[name] = withOptions(child_process[name], at, name === 'fork');
}

// Which of V2's stdout and stderr are terminals, as [columns, rows], from init (9.3): fds 1 and 2,
// process.stdout and process.stderr answer for where V2 writes them, as Node's own would there,
// so colors and live bars show on a terminal and stay out of a file (9.9, DOCS 4.6). The size is
// the one at the worker's start.
const terminals = { stdout: null, stderr: null };
const rawIsatty = tty.isatty;
tty.isatty = function isatty(fd) {
  if (fd === 1 || fd === 2) return terminals[fd === 1 ? 'stdout' : 'stderr'] !== null;
  return rawIsatty(fd);
};
function seeTerminal(w, [columns, rows]) {
  // tty.WriteStream's own methods, which write their escape sequences with w.write.
  w.isTTY = true;
  w.columns = columns;
  w.rows = rows;
  for (const name of ['getColorDepth', 'hasColors', 'cursorTo', 'moveCursor', 'clearLine', 'clearScreenDown', 'getWindowSize']) {
    w[name] = tty.WriteStream.prototype[name];
  }
}
Module.syncBuiltinESMExports();

// 3. A block can't end the worker; the original exit is kept for `bye` (9.10).
process.exit = function (code) {
  const arg = code === undefined ? '' : String(code);
  // V2's exit takes a whole number of 32 bits, as Node uses of one, a text too; it refuses anything else.
  const asked = (arguments.length ? code : process.exitCode) ?? 0;
  const n = typeof asked === 'string' && asked ? Number(asked) : asked;
  const status = Number.isSafeInteger(n) ? n | 0 : 1;
  const err = new Error(`process.exit(${arg}) can't end V2's JavaScript worker; throw an error instead, or end the program with V2's exit(${arg || status ? status : ''})`);
  // As e.data.exit_code in V2 (9.6), so `catch (e) { exit(e.data.exit_code) }` ends as asked.
  err.exit_code = status;
  if (ctrlC) interrupt();
  throw err;
};

// 4. The host owns Ctrl+C; errors with no call to attach to are printed and the worker goes on.
// Raised by the block's own code: a library that keeps the terminal in raw mode does it for the key Ctrl+C.
process.on('SIGINT', interrupt);
process.on('SIGCONT', () => {
  // After Ctrl+Z the terminal is as the shell has set it.
  stale ||= raw;
  if (raw) rawMode(true);
});
// Ctrl+Z at readline's prompt is a key there (raw mode), and it stops its own process: that is V2, which stops its workers
// and goes on with them.
const rawKill = process.kill;
process.kill = (pid, signal) => rawKill.call(process, pid === process.pid && signal === 'SIGTSTP' ? process.ppid : pid, signal);
function isAggregate(e) {
  // An AggregateError or a subclass, from any realm.
  try {
    let p = e;
    for (let i = 0; i < 32 && p !== null && typeof p === 'object'; i++) {
      p = Object.getPrototypeOf(p);
      if (p && Object.hasOwn(p, 'constructor') && p.constructor?.name === 'AggregateError') return true;
    }
  } catch {} // a `constructor` getter or Proxy trap that throws
  return false;
}

function emitted(e) {
  // An 'error' event nobody listens for: Node throws the event's own error only if it is of Node's
  // realm, which a block's isn't (12.4), else the text of its stack with the error as `context`.
  const { isNativeError } = util.types;
  return isNativeError(e) && e.code === 'ERR_UNHANDLED_ERROR' && isNativeError(e.context) ? e.context : e;
}

function printUnattached(prefix, e) {
  // With the frames 12.6 keeps, by line (a frame's column is the body's, not the file's), and its
  // causes as V2 prints them; an error from V2 also says its type and where V2 raised it.
  const lines = [];
  const shown = new Set(); // an error in its own causes or group, or in two, is shown once
  const describe = (e, head, indent) => {
    const fromV2 = e instanceof V2Error;
    const title = `${indent}${head}${errorName(e)}: ${fromV2 && e.type !== 'Error' ? `${e.type}: ` : ''}${errorMessage(e)}`;
    if (e !== null && typeof e === 'object') {
      if (shown.has(e)) return void lines.push(`${title} (shown above)`);
      shown.add(e);
    }
    lines.push(title);
    const raised = fromV2 && e._v2 && Array.isArray(e._v2.trace) ? e._v2.trace[0] : null;
    if (typeof raised === 'string') lines.push(`${indent}    at ${raised}`);
    for (const f of frames(e)) lines.push(`${indent}    at ${f.func ? `${f.func} (${f.file}:${f.line})` : `${f.file}:${f.line}`}`);
    // From any realm: each block runs in a context of its own.
    if (isAggregate(e) && Array.isArray(e.errors) && indent.length < 2 * MAX_CAUSES) {
      for (const inner of e.errors.slice(0, MAX_CAUSES)) describe(inner, '', indent + '  ');
    }
  };
  try {
    e = emitted(e);
    describe(e, prefix, '');
    const chain = new Set([e]);
    let cause = e;
    for (let i = 0; i < MAX_CAUSES; i++) {
      cause = cause !== null && typeof cause === 'object' ? (cause instanceof V2Error ? cause._cause : cause.cause) : undefined;
      if (cause === undefined || cause === null) break;
      // A cause shown before (a group's member) still leads on to its own; a cycle stops.
      const cycle = chain.has(cause);
      chain.add(cause);
      describe(cause, 'caused by: ', '');
      if (cycle) break;
    }
  } catch {
    lines.push(`${prefix}<an error that can't be printed>`); // a revoked Proxy, a throwing trap
  }
  const text = lines.join('\n') + '\n';
  if (text === lastUnattached.text) {
    lastUnattached.count += 1;
    if (lastUnattached.count === 1) writeOut('stderr!', '(the same error again; further repeats are not shown)\n');
    return;
  }
  lastUnattached.text = text;
  lastUnattached.count = 0;
  writeOut('stderr!', text);
}
const lastUnattached = { text: null, count: 0 };
// A script of Node's ends with such an error. While a block reads standard input it is the block's, whose wait may never end
// else: a key listener that throws at Ctrl+C has the terminal in raw mode.
const uncaught = (what) => (e) => {
  const fail = readsOn ? readsOn.failed : feeding || reads() ? fails : null;
  feeding = false;
  fail ? fail(e) : printUnattached(what, e);
};
process.on('uncaughtException', uncaught('uncaught exception: '));
process.on('unhandledRejection', uncaught('unhandled rejection: '));
// Node prints an ExperimentalWarning the first time types are stripped (12.5).
const rawEmitWarning = process.emitWarning;
process.emitWarning = function (warning, ...rest) {
  const type = typeof rest[0] === 'string' ? rest[0] : rest[0] && rest[0].type;
  const text = warning && warning.message ? warning.message : String(warning);
  if (type === 'ExperimentalWarning' && /Type Stripping|stripTypeScriptTypes|vm\.USE_MAIN_CONTEXT_DEFAULT_LOADER|importModuleDynamically/i.test(text)) return;
  return rawEmitWarning.call(process, warning, ...rest);
};
// A file of the user's that Node read as CommonJS: V2's error names the package.json (13.5).
// Node's loader emits that warning past process.emitWarning, to the 'warning' listeners.
const nodeWarnings = process.listeners('warning');
process.removeAllListeners('warning');
process.on('warning', (w) => {
  const text = w && typeof w.message === 'string' ? w.message : String(w);
  if (/^Failed to load the ES module: /.test(text) && !/\/node_modules\//.test(text)) return;
  for (const l of nodeWarnings) l.call(process, w);
});

// ---------------------------------------------------------------------------------------------
// Handles (11.1) and V2 function stubs (11.8)

const handles = new Map(); // hid -> {obj, count, batch}
const byObj = new Map(); // obj -> hid (objects by identity, symbols and BigInts by value)
let nextHid = 0;

function typeName(obj) {
  if (typeof obj === 'symbol') return 'symbol';
  if (typeof obj === 'bigint') return 'bigint';
  if (typeof obj === 'function') return isClass(obj) ? 'class' : 'function';
  try {
    const c = obj && obj.constructor;
    if (c && typeof c.name === 'string' && c.name) return c.name;
    // No named constructor, as for an async generator: its tag, `AsyncGenerator`.
    const tag = Object.prototype.toString.call(obj).slice(8, -1);
    if (tag && tag !== 'Object') return tag;
  } catch {}
  return 'Object';
}

function handleTag(obj) {
  let hid = byObj.get(obj);
  if (hid === undefined) {
    hid = ++nextHid;
    handles.set(hid, { obj, count: 0, batch: false });
    byObj.set(obj, hid);
  }
  handles.get(hid).count += 1;
  counted.push(hid);
  const tag = { $v2: 'h', id: hid, type: wellFormed(typeName(obj)) };
  if (typeof obj === 'function') tag.callable = true;
  return tag;
}

function releaseHandles(ids) {
  for (const hid of ids) {
    const entry = handles.get(hid);
    if (!entry) continue;
    entry.count -= 1;
    if (entry.count <= 0) {
      handles.delete(hid);
      byObj.delete(entry.obj);
      pendingItems.delete(hid);
    }
  }
}

const stubs = new Map(); // callable id -> WeakRef to its one stub
const stubCells = new WeakMap(); // stub -> {id, n}
let stubsSinceGc = 0;
const finalizer = new FinalizationRegistry((cell) => {
  if (stubs.get(cell.id)?.deref() === undefined) stubs.delete(cell.id);
  for (let i = 0; i < cell.n; i++) fnReleases.push(cell.id);
});

function stubFor(id, name, params) {
  let s = stubs.get(id)?.deref();
  if (s === undefined) {
    const cell = { id, n: 0 };
    const label = name || 'function';
    s = { [label]: function (...args) { return hostCall({ fn: id }, args, label); } }[label];
    // As many parameters as the V2 func has before its first default: Express calls a 4-argument
    // function as error middleware, and curry waits for that many (11.8).
    if (Array.isArray(params)) Object.defineProperty(s, 'length', { value: params.length });
    stubCells.set(s, cell);
    stubs.set(id, new WeakRef(s));
    finalizer.register(s, cell);
    stubsSinceGc += 1;
  }
  stubCells.get(s).n += 1;
  return s;
}

const routeStubs = new WeakMap(); // route stub -> route id (13.7)

function routeStub(route, name) {
  // A function an inner @import brings in through V2: another engine's, or V2's (13.7).
  const s = { [name]: function (...args) { return hostCall({ route }, args, name); } }[name];
  routeStubs.set(s, route);
  // Used as a value (`VERSION + "!"`, `${VERSION}`), it would print this code: a block imports
  // functions only, and a constant whose block hasn't run yet isn't known to be one (13.7).
  const asValue = () => {
    throw new V2Error('ImportError', `'${name}' is imported as a function, and used here as a value: a block imports only functions; for a constant, pass it in as a block arg`);
  };
  Object.defineProperty(s, Symbol.toPrimitive, { value: asValue });
  Object.defineProperty(s, 'toString', { value: asValue });
  return s;
}

const isV2Function = (x) => typeof x === 'function' && (stubCells.has(x) || routeStubs.has(x));

// ---------------------------------------------------------------------------------------------
// Marshaling (10.2-10.5, 10.7)

const I64_MIN = -(2n ** 63n);
const I64_MAX = 2n ** 63n - 1n;

function surrogateCheck(s) {
  if (!s.isWellFormed()) {
    const fixed = s.toWellFormed(); // the first character it changes is the lone surrogate
    let i = 0;
    while (s.charCodeAt(i) === fixed.charCodeAt(i)) i++;
    const cp = [...s.slice(0, i)].length;
    throw new Fail('MarshalError', `string contains an unpaired surrogate (U+${s.charCodeAt(i).toString(16).toUpperCase()}) at index ${cp}`);
  }
  return s;
}

const ownFunction = (d) => d !== undefined && typeof d.value === 'function' && !stubCells.has(d.value) && !routeStubs.has(d.value);

// As Reflect.ownKeys, in a third of the time.
function ownKeys(x) {
  const names = Object.getOwnPropertyNames(x);
  const symbols = Object.getOwnPropertySymbols(x);
  return symbols.length ? [...names, ...symbols] : names;
}

// Its own member k, whatever Object.prototype has or refuses; an assignment, where it does the same, takes a sixth of the time.
function setOwn(out, k, value) {
  if (k in out) Object.defineProperty(out, k, { value, enumerable: true, writable: true, configurable: true });
  else out[k] = value;
}

function isPlainObject(x) {
  const p = Object.getPrototypeOf(x);
  if (p === null) return true;
  if (Object.getPrototypeOf(p) !== null) return false;
  try {
    return typeof p.constructor === 'function' && p.constructor.name === 'Object';
  } catch {
    return false;
  }
}

function encode(x, depth = 0, open = new Walk()) {
  // A JS value for V2 (10.7): plain data copied, anything else a handle.
  if (x === undefined || x === null) return null;
  const t = typeof x;
  if (t === 'boolean') return x;
  if (t === 'number') {
    if (Number.isNaN(x)) return { $v2: 'float', v: 'nan' };
    if (!Number.isFinite(x)) return { $v2: 'float', v: x > 0 ? 'inf' : '-inf' };
    if (Number.isSafeInteger(x)) return x === 0 ? 0 : x;
    if (Number.isInteger(x) && x >= -(2 ** 63) && x < 2 ** 63) return { $v2: 'int', v: BigInt(x).toString() };
    return x;
  }
  if (t === 'bigint') return x >= I64_MIN && x <= I64_MAX ? { $v2: 'int', v: x.toString() } : handleTag(x);
  if (t === 'string') {
    open.spend(x.length);
    return surrogateCheck(x);
  }
  if (t === 'function' && stubCells.has(x)) {
    pinned.push(x);
    return { $v2: 'fn', id: stubCells.get(x).id };
  }
  if (t === 'function' && routeStubs.has(x)) return { $v2: 'fn', route: routeStubs.get(x) };
  if (t !== 'object' || util.types.isProxy(x)) return handleTag(x);
  if (x instanceof V2Error) return errorTag(x, depth, open);
  if (util.types.isUint8Array(x)) {
    open.spend(Math.ceil(x.byteLength / 3) * 4);
    return { $v2: 'bytes', b64: Buffer.from(x.buffer, x.byteOffset, x.byteLength).toString('base64') };
  }
  if (Array.isArray(x)) {
    if (depth >= MAX_DEPTH || open.has(x)) return handleTag(x);
    open.spend(2 * x.length);
    open.add(x);
    try {
      const out = new Array(x.length);
      for (let i = 0; i < x.length; i++) {
        try {
          out[i] = encode(x[i], depth + 1, open);
        } catch (e) {
          if (e instanceof Fail) e.steps.push(`[${i}]`);
          throw e;
        }
      }
      return out;
    } finally {
      open.delete(x);
    }
  }
  if (isPlainObject(x)) {
    if (depth >= MAX_DEPTH || open.has(x)) return handleTag(x);
    const keys = Object.keys(x);
    // One that carries its own functions is behaviour, not data: copied, they'd lose `this`.
    if (ownKeys(x).some((k) => ownFunction(Object.getOwnPropertyDescriptor(x, k)))) return handleTag(x);
    open.spend(2 * keys.length);
    let opened = false; // only one with something in it to go into can be inside itself
    try {
      const out = {};
      let tagged = false;
      for (const k of keys) {
        surrogateCheck(k);
        if (k === '$v2') tagged = true;
        try {
          let v = x[k];
          if (typeof v === 'object' && v !== null && !opened) {
            open.add(x);
            opened = true;
          }
          v = encode(v, depth + 1, open);
          setOwn(out, k, v);
        } catch (e) {
          if (e instanceof Fail) e.steps.push(`["${k}"]`);
          throw e;
        }
      }
      return tagged ? { $v2: 'dict', v: out } : out;
    } finally {
      if (opened) open.delete(x);
    }
  }
  return handleTag(x);
}

function encodeValue(x, root, depth = 0) {
  // encode(x) for the frame member `root` (`value`, `args[0]`), `depth` levels down in the value
  // V2 decodes; a ConvertError says where (10.5).
  try {
    return encode(x, depth);
  } catch (e) {
    if (e instanceof Fail && !e.located) {
      e.located = true;
      // The whole value needs no path (10.5).
      if (root !== 'value' || e.steps.length) e.message += ` (at ${root}${e.steps.slice().reverse().join('')})`;
    }
    throw e;
  }
}

const textOrNull = (v) => (typeof v === 'string' ? wellFormed(v) : null);

function errorTag(e, depth = 0, open = new Walk(), causes = 0) {
  // A V2Error as an `error` tag (10.3). One that came from V2 keeps its members (location,
  // trace, the host's `ref`), but its data and cause are encoded again, so their handles and
  // stubs belong to this frame (11.1, 11.8; the host restores the ones it sent, 9.6). An error is
  // a nesting level, like a list or an object (10.5); one too deep or inside its own data is sent
  // as a handle.
  if (depth >= MAX_DEPTH || open.has(e)) return handleTag(e);
  const tag = e._v2
    ? { ...e._v2 }
    : {
        $v2: 'error', type: textOrNull(e.type) || 'Error', message: wellFormed(String(e.message)), lang: textOrNull(e.lang),
        foreign_type: textOrNull(e.foreign_type), file: null, line: null, col: null, trace: [],
      };
  open.add(e);
  try {
    tag.data = encode(e.data, depth + 1, open);
    tag.cause = e._cause instanceof V2Error && causes < MAX_CAUSES ? errorTag(e._cause, depth + 1, open, causes + 1) : null;
  } finally {
    open.delete(e);
  }
  return tag;
}

function decoded(m, j) {
  // A value of the frame m.
  return m.plain ? j : decode(j);
}

function decode(j) {
  // A V2 value in JavaScript (10.7), top down (10.1), in the adapter's realm.
  if (Array.isArray(j)) return j.map(decode);
  if (j !== null && typeof j === 'object') {
    if (Object.prototype.hasOwnProperty.call(j, '$v2')) return decodeTag(j);
    const out = {};
    for (const k of Object.keys(j)) setOwn(out, k, decode(j[k]));
    return out;
  }
  return j;
}

function decodeTag(j) {
  const tag = j.$v2;
  switch (tag) {
    case 'h':
      return handleEntry(j.id).obj;
    case 'fn':
      return 'unit' in j ? realTarget(j.unit, j.name) : stubFor(j.id, j.name, j.params);
    case 'int': {
      const n = BigInt(j.v);
      return n >= -(2n ** 53n - 1n) && n <= 2n ** 53n - 1n ? Number(n) : n;
    }
    case 'bytes':
      return Buffer.from(j.b64, 'base64');
    case 'float':
      return { nan: NaN, inf: Infinity, '-inf': -Infinity }[j.v];
    case 'error': {
      const e = new V2Error(j.type, j.message, decode(j.data ?? null), j.lang ?? null, j.foreign_type ?? null);
      Object.defineProperty(e, '_cause', { value: j.cause && typeof j.cause === 'object' ? decode(j.cause) : null, enumerable: false });
      e._v2 = j;
      cleanStack(e, j);
      return e;
    }
    case 'dict': {
      const out = {};
      for (const k of Object.keys(j.v)) setOwn(out, k, decode(j.v[k]));
      return out;
    }
  }
  throw new Fail('ProtocolError', `an unknown '$v2' tag '${tag}'`);
}

// ---------------------------------------------------------------------------------------------
// Errors as `err` payloads (9.6, 12.6)

const sources = new Map(); // .v2 path -> Map(line -> body text line), kept by rememberSource
// .v2 path -> Map(body's first line -> rows) for bodies holding U+2028 or U+2029, which V8 counts
// as line breaks: row k is V8's line first + k as [.v2 line, UTF-16 offset of its segment].
const shifted = new Map();

function rememberSource(file, first, source) {
  let lines = sources.get(file);
  if (!lines) sources.set(file, (lines = new Map()));
  source.split('\n').forEach((text, i) => lines.set(first + i, text));
  if (!/[\u2028\u2029]/.test(source)) return;
  const rows = [];
  source.split('\n').forEach((text, i) => {
    rows.push([first + i, 0]);
    for (let j = 0; j < text.length; j++) if (text[j] === '\u2028' || text[j] === '\u2029') rows.push([first + i, j + 1]);
  });
  if (!shifted.has(file)) shifted.set(file, new Map());
  shifted.get(file).set(first, rows);
}

function realPosition(file, line, utf16col) {
  // V8's line and 1-based UTF-16 column (or null) as the .v2 line and the code-point column
  // within it; columns only for .v2 files (12.6).
  let real = line;
  let offset = 0;
  for (const [first, rows] of shifted.get(file) || []) {
    const row = rows[line - first];
    if (row) {
      [real, offset] = row;
      break;
    }
  }
  const text = sources.get(file)?.get(real);
  return [real, text === undefined || utf16col === null ? null : codePointCol(text, utf16col + offset)];
}

function codePointCol(text, utf16col) {
  // A 1-based column in UTF-16 units as 1-based code points (12.6).
  return [...text.slice(0, Math.max(0, utf16col - 1))].length + 1;
}

// V8's frame lines: `at NAME (LOC)` ends with `)`, `at LOC` doesn't, so a path holding ` (`
// (`New folder (2)`) stays a path.
const NAMED_FRAME = /^\s*at (.+?) \((.+):(\d+):(\d+)\)$/;
const BARE_FRAME = /^\s*at (.+):(\d+):(\d+)$/;
const DISPATCH = new Set(['handle', 'handleSync']); // where the request being answered starts

function frames(e) {
  // This request's frames only: those of a request still waiting below it are V2's to place
  // (9.6), and frame-like text in the message (another error's stack) is not a frame.
  let stack = '';
  let message = '';
  try {
    if (e && typeof e.stack === 'string') stack = e.stack;
    if (e && typeof e.message === 'string') message = e.message;
  } catch {} // a `message` getter that throws, read by Node to format the stack
  const header = message ? stack.indexOf(message) : -1;
  if (header >= 0) stack = stack.slice(header + message.length);
  const out = [];
  for (const line of stack.split('\n')) {
    const named = NAMED_FRAME.exec(line);
    const m = named || BARE_FRAME.exec(line);
    if (!m) continue;
    let [func, file, lineNo, col] = named ? m.slice(1) : [undefined, ...m.slice(1)];
    if (file === ADAPTER && func && DISPATCH.has(func.replace(/^async /, ''))) break;
    if (file.startsWith('node:') || file === ADAPTER || file.startsWith('evalmachine.')) continue;
    if (file.startsWith('file://')) file = url.fileURLToPath(file);
    const [real, cp] = realPosition(file, Number(lineNo), Number(col));
    out.push({
      file: wellFormed(file), line: real, col: cp,
      // `Module.f`: V8's name for a function called through a module's namespace.
      func: func ? wellFormed(func.replace(/^(?:async |new )/, '').replace(/^Module\./, '')) : null,
    });
  }
  return out;
}

function cleanStack(e, j) {
  // A V2Error's stack as a log shows it (14.2): its V2 type, where V2 raised it, then the frames
  // of this request's code that called V2, without the adapter's own.
  const lines = [`V2Error: ${j.type && j.type !== 'Error' ? `${j.type}: ` : ''}${j.message}`];
  if (Array.isArray(j.trace) && typeof j.trace[0] === 'string') lines.push(`    at ${j.trace[0]}`);
  for (const line of String(e.stack).split('\n').slice(1)) {
    const named = NAMED_FRAME.exec(line);
    const m = named || BARE_FRAME.exec(line);
    if (!m) continue;
    const [func, file] = named ? m.slice(1, 3) : [undefined, m[1]];
    if (file === ADAPTER && func && DISPATCH.has(func.replace(/^async /, ''))) break;
    if (file.startsWith('node:') || file === ADAPTER || file.startsWith('evalmachine.')) continue;
    lines.push(line);
  }
  try {
    Object.defineProperty(e, 'stack', { value: lines.join('\n'), writable: true, configurable: true, enumerable: false });
  } catch {}
}

function errorName(e) {
  if (e === null || (typeof e !== 'object' && typeof e !== 'function')) return typeof e;
  let name;
  try {
    name = e.name;
    if (typeof name !== 'string') return typeName(e);
  } catch {
    return 'Error';
  }
  // A class that sets no `name` of its own still says what it is, as a Python class does.
  try {
    const C = e.constructor;
    const own = typeof C === 'function' && typeof C.name === 'string' ? C.name : '';
    if (own && own !== name && !Object.hasOwn(e, 'name') && C.prototype && !Object.hasOwn(C.prototype, 'name') && plainName(e)) return own;
  } catch {} // a `constructor` getter or Proxy trap that throws
  return name;
}

function plainName(e) {
  // `name` is a base class's plain value, not computed for this error (DOMException's getter).
  let p = Object.getPrototypeOf(e);
  while (p && !Object.hasOwn(p, 'name')) p = Object.getPrototypeOf(p);
  const d = p && Object.getOwnPropertyDescriptor(p, 'name');
  return !!d && 'value' in d;
}

function errorMessage(e) {
  // A thrown value that isn't an error (`throw { code: 42 }`) shows as `str(h)` would show it,
  // not as `[object Object]` (11.3).
  try {
    if (e !== null && typeof e === 'object' && typeof e.message === 'string') return e.message;
    return strOf(e);
  } catch {
    return '<unprintable>';
  }
}

// What to do about an error the adapter raises, sent as its `hint` (9.6); not an own property,
// which would go in e.data.
const errorHints = new WeakMap();
// Where in a block an error came from when its own stack doesn't say (blockRequire).
const errorCallers = new WeakMap();

function serialize(e, depth = 0) {
  // An exception, or any thrown value, as `err.error` (9.6).
  e = emitted(e);
  if (e instanceof Fail) {
    const out = { type: e.kind, message: wellFormed(e.message), foreign_type: null, trace: [] };
    if (errorHints.has(e)) out.hint = errorHints.get(e);
    return out;
  }
  const trace = e && e.v2Frame ? [e.v2Frame, ...frames(e)] : frames(e);
  if (e !== null && typeof e === 'object' && errorCallers.has(e)) trace.push(errorCallers.get(e));
  if (e instanceof V2Error) {
    const wire = e.type === 'ConvertError' ? 'MarshalError' : e.type;
    const kind = KINDS.includes(wire) ? wire : 'ForeignError';
    const out = { type: kind, message: wellFormed(String(e.message)), foreign_type: kind !== wire ? 'V2Error' : textOrNull(e.foreign_type), trace };
    // An error from V2 goes back as it was; one made in JS is reported like any exception, so
    // its kind is filtered and it can't make V2 exit 3.
    if (e._v2) {
      try {
        out.v2 = errorTag(e);
      } catch (err) {
        if (!(err instanceof Fail)) throw err;
        rollbackCounts();
        out.v2 = { ...e._v2, data: null, cause: null };
      }
    }
    return out;
  }
  const out = { type: 'ForeignError', message: wellFormed(errorMessage(e)), foreign_type: wellFormed(errorName(e)), trace };
  if (e !== null && typeof e === 'object' && errorHints.has(e)) out.hint = errorHints.get(e);
  // Its cause, else a group's first error, as for Python's: fetch's and Promise.any's say why there.
  let cause = e !== null && typeof e === 'object' ? e.cause : undefined;
  if (cause === undefined && isAggregate(e) && Array.isArray(e.errors)) cause = e.errors[0];
  if (cause !== undefined && depth < MAX_CAUSES) out.cause = serialize(cause, depth + 1);
  const data = ownData(e);
  if (data) out.data = data;
  return out;
}

// An error's own simple fields, as e.data in V2 (9.6): Node's code, errno, syscall and path, a
// CLI library's exitCode. Strings, finite numbers, booleans and null only; at most 32.
function ownData(e) {
  if (e === null || typeof e !== 'object') return null;
  let keys;
  try {
    keys = Object.keys(e);
  } catch {
    return null;
  }
  const data = {};
  let n = 0;
  for (const k of keys) {
    if (n >= 32 || k === 'message' || k === 'stack' || k === 'cause' || k === '$v2') continue;
    let v;
    try {
      v = e[k];
    } catch {
      continue;
    }
    // A number V2 holds exactly: a float, or an int within 2^53.
    const num = typeof v === 'number' && Number.isFinite(v) && (!Number.isInteger(v) || Number.isSafeInteger(v));
    if (typeof v === 'string') v = wellFormed(v);
    else if (!(v === null || typeof v === 'boolean' || num)) continue;
    data[wellFormed(k)] = v;
    n++;
  }
  return n ? data : null;
}

// ---------------------------------------------------------------------------------------------
// Calls into V2 (14.2)

let nextOutId = 0;

function hostCall(target, args, name) {
  const top = stack[stack.length - 1];
  // A route (an @import in a block) may lead to another language: only a stub is V2's (13.7).
  const what = 'route' in target ? `'${name}'` : target === stdinFn ? 'reading standard input' : `V2 function '${name}'`;
  if (!top || top.kind !== 'request') throw new V2Error('Error', `${what} called outside an active V2 call: JavaScript called it while V2 wasn't waiting on JavaScript (a server, timer or event after its call returned); keep V2 in a call while it serves, as in an exported async function that resolves when the server should stop`);
  if (target !== stdinFn) giveBack();
  let frame;
  try {
    frame = { t: 'call', id: 0, target, args: args.map((a, i) => encodeValue(a, `args[${i}]`)), kwargs: {} };
  } catch (e) {
    rollbackCounts();
    if (e instanceof Fail) throw new V2Error(v2Type(e.kind), e.message);
    throw e;
  }
  frame.id = ++nextOutId;
  try {
    send(frame);
  } catch (e) {
    if (e instanceof TooBig) throw new V2Error('ConvertError', tooBigMessage(Number(e.message)));
    throw e;
  }
  stack.push({ kind: 'waiting', id: frame.id });
  try {
    return serveSync(frame.id);
  } finally {
    stack.pop();
    if (target !== stdinFn) readAgain();
  }
}

// ---------------------------------------------------------------------------------------------
// Units (12.4, 12.5)

// Own names of the main realm's globalThis that a fresh context lacks: Node's globals.
const NODE_GLOBALS = (() => {
  const fresh = new Set(Object.getOwnPropertyNames(runInNewContext('globalThis')));
  return Object.getOwnPropertyNames(globalThis).filter((k) => !fresh.has(k) && k !== 'global' && k !== 'console');
})();

const NODE_NAMES = new Set(NODE_GLOBALS);
const NODE_ENUMERABLE = new Set(NODE_GLOBALS.filter((k) => Object.prototype.propertyIsEnumerable.call(globalThis, k)));

const IDENT = /^[\p{ID_Start}$_][\p{ID_Continue}$‌‍]*$/u;
const KEYWORDS = ('break case catch class const continue debugger default delete do else enum export extends false finally ' +
  'for function if import in instanceof new null return super switch this throw true try typeof var void while with').split(' ');
// Words only strict code (or a module) refuses: names in the sloppy scripts blocks run as, but V2
// keeps them out of block args and aliases all the same (12.2).
const STRICT = new Set(['yield', 'let', 'static', 'implements', 'interface', 'package', 'private', 'protected', 'public', 'await']);
const RESERVED = new Set([...KEYWORDS, ...STRICT]);
const PROVIDED = new Set(['undefined', 'NaN', 'Infinity', 'globalThis', '__proto__']);

function checkName(k, what = 'block arg', lang = 'js') {
  // A block arg or an inner @import's alias, which the block's code reaches by name (12.2): else a
  // ValueError that names one it can reach.
  if (IDENT.test(k) && !RESERVED.has(k) && !PROVIDED.has(k)) return k;
  const other = (name) => (what === 'block arg'
    ? `pass it under another name, as in @${lang}(${name}: …)`
    : `import it under another name, as in @import … as ${name} from …`);
  if (PROVIDED.has(k) || STRICT.has(k)) throw new Fail('ValueError', `${what} '${k}' is reserved in @${lang} blocks: ${other(k.replace(/^_+|_+$/g, '') + '_')}`);
  throw new Fail('ValueError', `${what} '${k}' is not a valid JavaScript name: ${other(IDENT.test(k) ? k + '_' : 'name')}`);
}

// What a block's `instanceof` of these takes besides its own realm's (12.4).
const CLASSES = ['Object', 'Function', 'Array', 'Promise', 'Map', 'Set', 'Date', 'RegExp', 'ArrayBuffer', 'DataView',
  'Int8Array', 'Uint8Array', 'Uint8ClampedArray', 'Int16Array', 'Uint16Array', 'Int32Array', 'Uint32Array', 'Float32Array',
  'Float64Array', 'BigInt64Array', 'BigUint64Array', 'Error', 'AggregateError', 'EvalError', 'RangeError', 'ReferenceError',
  'SyntaxError', 'TypeError', 'URIError'];
const isInstance = Function.prototype[Symbol.hasInstance];

// `e instanceof Error` in a block holds for the errors of this realm too, where Node, packages and V2 make their values.
// Only for the class itself: `class NotFound extends Error` inherits this function, and stays exact.
function shareClasses(realm) {
  for (const name of CLASSES) {
    const own = realm[name];
    const main = globalThis[name];
    const value = function (x) { return isInstance.call(this, x) || (this === own && isInstance.call(main, x)); };
    Object.defineProperty(own, Symbol.hasInstance, { value, configurable: true });
  }
}

function newContext(file, source) {
  // One vm context (one realm) per unit: private top-level names (12.4).
  const sb = {};
  const module = { exports: {} };
  // Forwarded, not copied: reading a descriptor loads a lazy global (`FormData` is all of undici),
  // so nothing loads until a block uses it.
  for (const k of NODE_GLOBALS) {
    const enumerable = NODE_ENUMERABLE.has(k);
    Object.defineProperty(sb, k, {
      configurable: true, enumerable,
      get: () => globalThis[k],
      set(v) { Object.defineProperty(this, k, { value: v, writable: true, configurable: true, enumerable }); },
    });
  }
  Object.assign(sb, { console, module, exports: module.exports, require: blockRequire(file), __filename: file, __dirname: path.dirname(file) });
  const ctx = vm.createContext(sb);
  sb.global = vm.runInContext('Error.stackTraceLimit = 50; globalThis', ctx);
  if (source.includes('instanceof')) shareClasses(sb.global);
  return ctx;
}

// A block's require. An ES module it requires runs with nothing of the block on the stack (Node's
// require of an ES module), so an error from its top level would be placed at the block's first
// line: the require call is kept as the error's outermost frame (12.6).
function blockRequire(file) {
  const req = Module.createRequire(file);
  const require = function require(id) {
    try {
      return req(id);
    } catch (e) {
      if (e !== null && typeof e === 'object' && !errorCallers.has(e) && !frames(e).some((f) => f.file === file)) {
        const site = frames(new Error()).find((f) => f.file === file);
        if (site) errorCallers.set(e, site);
      }
      loadHint(e, id);
      throw e;
    }
  };
  return Object.assign(require, req);
}

const NO_RETURN = (m) => 'return works only inside a function' + (m.kind === 'action' ? " — a block's value is its last expression: write it on the last line, without return" : '');
const EXPLAIN = [
  ['Cannot use import statement outside a module', ({ lang }) => `import statements are not allowed in @${lang} blocks — use require(...), await import(...) inside an async function, or @import x from js.<package>`],
  ["Unexpected token 'export'", ({ lang }) => `export statements are not allowed in @${lang} blocks — use @export name`],
  ['await is only valid in async functions', ({ lang }) => `top-level await is not allowed in @${lang} blocks — end the block with a Promise (it is awaited) or export an async function`],
  ['Illegal return statement', NO_RETURN],
  ['Return statement is not allowed here', NO_RETURN], // TypeScript's stripper
];

// Where a body's code ends: the last line that isn't blank or a // comment, from 1, and the column
// after its text. V8 and the stripper put an error at the end of the input on a blank line below it,
// which can be the next block's, or give it no column (12.6). (A line with a ` may start in a text.)
function codeEnd(src) {
  const lines = src.split('\n');
  const last = Math.max(0, lines.findLastIndex((l) => !/^\s*(?:\/\/[^`]*)?$/.test(l)));
  return [last + 1, textEnd(lines[last])];
}
const textEnd = (text) => [...text.trimEnd()].length + 1;

function compileOrExplain(src, m) {
  try {
    return new vm.Script(src, { filename: m.file, lineOffset: m.line - 1, importModuleDynamically: vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER });
  } catch (e) {
    if (e && e.name === 'SyntaxError') {
      const hit = EXPLAIN.find(([needle]) => String(e.message).includes(needle));
      if (hit) e.message = hit[1](m);
      // V8 puts the location on the stack's first line, `file:line`, then the source line and
      // a caret under the column.
      const loc = /^(.*):(\d+)\r?\n(?:[^\n]*\r?\n([ \t]*)\^)?/.exec(e.stack || '');
      if (loc && loc[1] === m.file) {
        const text = src.split('\n')[Number(loc[2]) - m.line] ?? '';
        // `{"k": t}` on a line of its own: an object read as a block of code (DOCS 4).
        if (String(e.message) === "Unexpected token ':'" && /^\s*\{/.test(text)) {
          e.message = 'an object at the start of a statement needs parentheses, as in ({a: 1}): JavaScript reads { there as a block of code';
        }
        // A decorator: Node's JavaScript has none yet, and TypeScript's are more than types.
        // At a line's start or where the caret is (`class B { @d m() {} }`).
        const caret = loc[3] === undefined ? -1 : loc[3].length;
        if (String(e.message) === 'Invalid or unexpected token' && (/^\s*@[A-Za-z_$]/.test(text) || text[caret] === '@')) {
          e.message = m.lang === 'ts'
            ? "decorators aren't supported in @ts blocks: Node runs TypeScript by removing its types, and a decorator is code"
            : "decorators aren't part of the JavaScript Node runs yet";
        }
        let [line, col] = realPosition(m.file, Number(loc[2]), loc[3] === undefined ? null : loc[3].length + 1);
        if (e.message === 'Unexpected end of input') {
          [line, col] = codeEnd(m.source);
          line += m.line - 1;
        }
        e.v2Frame = { file: m.file, line, col, func: null };
      }
    }
    throw e;
  }
}

// Node shows the stripper's source line laid out for a terminal: a tab as two columns, a wide
// character (CJK, emoji) as two, a combining mark as none.
const WIDE = /[\u1100-\u115F\u2E80-\u303E\u3041-\u33FF\u3400-\u4DBF\u4E00-\u9FFF\uA000-\uA4CF\uAC00-\uD7A3\uF900-\uFAFF\uFE30-\uFE4F\uFF00-\uFF60\uFFE0-\uFFE6\u{20000}-\u{3FFFD}]|\p{Emoji_Presentation}/u;
const ZERO_WIDTH = /[\p{Mn}\p{Me}\u200B-\u200F]/u;

function codePointAtWidth(text, width, tab = 2) {
  // The 1-based code-point column under a caret `width` display columns in; null without one.
  if (width === null || width === undefined) return null;
  let at = 0;
  let col = 1;
  for (const ch of text) {
    if (at >= width) break;
    at += ch === '\t' ? tab : ZERO_WIDTH.test(ch) ? 0 : WIDE.test(ch) ? 2 : 1;
    col += 1;
  }
  return col;
}

function snippetPosition(message) {
  // Node 22's stripper reports like swc: `  x what`, then numbered source lines (` 2 | code`)
  // with a caret line under the one that failed (`   :   ^^^`), a tab drawn 4 wide. The body
  // line, and the caret's display width into its code: null for what takes several lines, which
  // has an arrow at its first (` 2 | ,-> code`), and at the end of the input, which has no mark.
  const lines = message.split('\n');
  let first = null;
  let shown = null;
  for (let i = 0; i < lines.length; i++) {
    const code = /^\s*(\d+) [|\u2502] ?(?=([,\u256d][-\u2500])?)/.exec(lines[i]);
    if (!code) continue;
    const under = lines[i + 1] ?? '';
    const caret = under.indexOf('^');
    if (caret >= 0 && /^\s*[:\u00b7]/.test(under)) return [Number(code[1]), Math.max(0, caret - code[0].length)];
    shown = [Number(code[1]), null];
    if (code[2]) first ??= shown;
  }
  return first ?? shown;
}

function stripTypes(src, m) {
  try {
    return Module.stripTypeScriptTypes(src, { mode: 'strip' });
  } catch (e) {
    const full = String(e && e.message ? e.message : e);
    // Node 22 puts a source snippet under a first line `  x what`; the message is that line.
    const snippet = snippetPosition(full);
    const what = /^\s*[x\u00d7] (.+)$/m.exec(full);
    const message = snippet && what ? what[1].trim() : full;
    const hit = EXPLAIN.find(([needle]) => message.includes(needle));
    const err = new SyntaxError(hit ? hit[1](m) : e && e.code ? `${message} (${e.code})` : message);
    // The body position: the snippet's caret (Node 22), a `[line:col]` marker, or (Node 24) the
    // stack's first line `:line`, then source lines (the one before too) and a caret under the
    // column, or none for what takes several lines and at the end of the input.
    const stack = e && typeof e.stack === 'string' ? e.stack : '';
    const marker = /\[(\d+):(\d+)\]/.exec(message);
    const header = /^(?!\w*Error\b)[^\n]*:(\d+)\r?\n(?:(?:[^\n]*\r?\n)*?([ \t]*)\^+[ \t]*(?:\r?\n|$))?/.exec(stack);
    const bodyLine = (n) => src.split('\n')[n - 1] ?? '';
    let line = null;
    let col = null;
    if (snippet) [line, col] = [snippet[0], codePointAtWidth(bodyLine(snippet[0]), snippet[1], 4)];
    else if (marker) [line, col] = [Number(marker[1]), Number(marker[2])];
    else if (header) [line, col] = [Number(header[1]), codePointAtWidth(bodyLine(Number(header[1])), header[2]?.length)];
    if (line >= codeEnd(src)[0]) [line, col] = line === codeEnd(src)[0] && col ? [line, col] : codeEnd(src);
    if (line !== null) err.v2Frame = { file: m.file, line: m.line + line - 1, col, func: null };
    err.stack = stack || 'SyntaxError: ' + err.message;
    const hint = stripHint(e && e.code, message, null);
    if (hint) errorHints.set(err, hint);
    throw err;
  }
}

// TypeScript that is code, which type stripping refuses (ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX; on
// early Node 22 releases ERR_INVALID_TYPESCRIPT_SYNTAX, which their other syntax errors have too):
// what to write instead, by the feature Node's message names (DOCS 5, INTERNALS 12.5). For
// import = and export =, by where the code is: a .cts file is CommonJS, an .mts file an ES
// module, a .ts file either (its package.json says which), and a block takes require and @export.
const STRIP_CODES = new Set(['ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX', 'ERR_INVALID_TYPESCRIPT_SYNTAX']);
const STRIPPED = 'Node runs TypeScript by removing its types, and ';
const MODULE_FORMS = {
  cjs: ['const x = require("…")', 'module.exports = x'],
  esm: ['import x from "…"', 'export default x'],
  ts: ['const x = require("…") in CommonJS, or import x from "…" in an ES module', 'module.exports = x in CommonJS, or export default x in an ES module'],
  block: ['const x = require("…")', '@export x'],
};
const STRIP_HINTS = [
  [/\benum\b/, () => STRIPPED + 'an enum is code: use a const object, as in const Color = { Red: 0, Green: 1 } as const'],
  [/parameter property/, () => STRIPPED + 'a parameter property is code: declare the field and assign it in the constructor, as in who: string; constructor(who: string) { this.who = who }'],
  [/import equals/, (forms) => STRIPPED + `import x = require(…) is code: write ${forms[0]}`],
  [/export assignment/, (forms) => STRIPPED + `export = is code: write ${forms[1]}`],
  // Node 24's message for `module M { … }`, which also names `namespace`.
  [/`module` keyword/, () => "write namespace M for module M: Node's type stripping takes only that spelling, and only for a namespace of types (one with values is code: use a module of its own (a file) or an object, as in const NS = { x: 1 })"],
  [/namespace/, () => STRIPPED + 'a namespace with values is code (an older Node, such as 22.13, refuses even one with only types): use a module of its own (a file) or an object, as in const NS = { x: 1 }'],
  [/angle-bracket/, () => STRIPPED + 'a <T>x cast is code: write x as T'],
];

// `file` is the TypeScript file that failed, or null for a block.
function stripHint(code, message, file) {
  // The line that says so: Node 22's message goes on with the source lines around it.
  const what = STRIP_CODES.has(code) ? String(message).split('\n').find((l) => /not supported/.test(l)) : undefined;
  const hit = what === undefined ? undefined : STRIP_HINTS.find(([re]) => re.test(what));
  if (!hit) return null;
  const kind = file === null ? 'block' : /\.cts$/i.test(file) ? 'cjs' : /\.mts$/i.test(file) ? 'esm' : 'ts';
  return hit[1](MODULE_FORMS[kind]);
}

// The file an error from loading one is about: its position (syntaxFrame), the `file:line` Node
// puts first on its stack, else what was required (an ES module's syntax error has no position,
// nor has a TypeScript one on Node 22).
function loadedFile(e, id) {
  const first = String(e.stack || '').split('\n')[0];
  const at = /^[A-Za-z]*Error\b/.test(first) ? null : /^(.+):\d+\r?$/.exec(first);
  return (e.v2Frame && e.v2Frame.file) || (at && at[1]) || id;
}

// Node has no JSX: a .jsx or .tsx file is code it can't run (13.5), unless a loader registered
// for its extension (NODE_OPTIONS=--require @babel/register) does, and then a syntax error in it
// is the code's own. The file, from Node's unknown-extension error, or a syntax error's.
const JSX_FILE = /\.[jt]sx$/i;

function jsxHint(e, id) {
  let file = null;
  const unknown = e.code === 'ERR_UNKNOWN_FILE_EXTENSION' ? /\bfor (.+)$/m.exec(String(e.message)) : null;
  if (unknown) file = unknown[1].trim();
  else if (e.name === 'SyntaxError') file = loadedFile(e, id);
  if (!file || !JSX_FILE.test(file)) return null;
  if (!unknown && Object.prototype.hasOwnProperty.call(Module._extensions, path.extname(file))) return null;
  return `Node has no JSX, so it can't run .jsx or .tsx files: compile ${path.basename(file)} first and import the .js your build writes (TypeScript without JSX can be a .ts file)`;
}

// The hint of an error from loading a file (a module V2 imports, or what a block requires).
function loadHint(e, id) {
  if (e === null || typeof e !== 'object' || errorHints.has(e)) return;
  let hint = null;
  try {
    hint = stripHint(e.code, String(e.message), loadedFile(e, id)) || jsxHint(e, id);
  } catch {} // an error whose fields throw keeps none
  if (hint) errorHints.set(e, hint);
}

const units = new Map(); // wire unit id -> {ctx, get, kinds} for definitions, {mod} for modules (14.2)

function inheritedBuiltin(o, n) {
  // `n` found on Object.prototype or Function.prototype only (13.5).
  for (let p = o; p !== null && p !== undefined; p = Object.getPrototypeOf(p)) {
    if (Object.prototype.hasOwnProperty.call(p, n)) return p === Object.prototype || p === Function.prototype;
  }
  return false;
}

function holds(o, n) {
  if (o === null || (typeof o !== 'object' && typeof o !== 'function')) return false;
  try {
    return n in o && !inheritedBuiltin(o, n);
  } catch {
    return false;
  }
}

function moduleAttr(mod, n) {
  // [value, the object it is read from] of a module's `n`, or null (13.5).
  if (mod === null || mod === undefined) return null;
  if (n === 'default') return [mod.default ?? mod, mod];
  if (holds(mod, n)) return [mod[n], mod];
  const d = mod.default;
  if (holds(d, n)) return [d[n], d];
  return null;
}

function unitAttr(u, name) {
  // [value, this] of `name` in a unit of this session, looked up now (12.4, 13.5).
  if ('mod' in u) {
    const r = moduleAttr(u.mod, name);
    if (!r) throw new Fail('NameError', `'${name}' is no longer defined`);
    return r;
  }
  try {
    return [exportLookup(u, name), u.get.get(name).self];
  } catch (e) {
    if (e && e.name === 'ReferenceError') throw new Fail('NameError', `'${name}' is no longer defined`);
    throw e;
  }
}

const withThis = new WeakMap(); // a module's function -> its module object -> what stands for it

function realTarget(unit, name) {
  // The function or class itself. One read from a module object keeps that `this`, as a call
  // through V2 does (13.5): only a plain call differs, everything else is the function's own.
  const [f, self] = unitAttr(units.get(unit), name);
  if (typeof f !== 'function' || self === undefined || isConstructor(f)) return f;
  if (!withThis.has(f)) withThis.set(f, new WeakMap());
  const stands = withThis.get(f);
  if (!stands.has(self)) stands.set(self, new Proxy(f, { apply: (t, that, args) => Reflect.apply(t, that === undefined ? self : that, args) }));
  return stands.get(self);
}

function unitStub(unit, name, route, alias) {
  // An inner @import from a block of this session that hasn't loaded yet (13.7). A Proxy, so calls,
  // `new`, `instanceof`, `class X extends` and static members reach the target, or say why not.
  const current = () => {
    const u = units.get(unit);
    if (!u) hostCall({ route }, [], alias); // V2 says why it isn't here (13.6)
    if (u.kinds && u.kinds.get(name) === 'value') throw new V2Error('ImportError', `'${name}' is a constant \u2014 pass it in as a block arg`);
    try {
      return unitAttr(u, name);
    } catch (e) {
      if (e instanceof Fail) throw new ReferenceError(e.message);
      throw e;
    }
  };
  const stub = new Proxy({ [alias]: function () {} }[alias], {
    apply(_, _this, args) {
      const [f, self] = current();
      if (typeof f !== 'function') throw new TypeError(`${name} is not a function`);
      return invoke(f, self, args);
    },
    construct(_, args, newTarget) {
      const [f] = current();
      if (typeof f !== 'function') throw new TypeError(`${name} is not a constructor`);
      return Reflect.construct(f, args, newTarget === stub ? f : newTarget);
    },
    get(_, k) {
      const [f] = current();
      return f === null || f === undefined ? undefined : Reflect.get(Object(f), k);
    },
  });
  return stub;
}

const importers = new Map(); // unit -> {ctx, alias, name, stub} of the blocks waiting for it (13.7)

function bindImporters(unit) {
  // Block `unit` has loaded, for V2 too: what imported from it gets the real thing.
  const u = units.get(unit);
  const waiting = (u && importers.get(unit)) || [];
  importers.delete(unit);
  for (const { ctx, alias, name, stub } of waiting) {
    if (ctx[alias] === stub && u.kinds.get(name) === 'func') defineData(ctx, alias, realTarget(unit, name));
  }
}

function bindImports(ctx, imports, keeps, lang) {
  for (const e of imports) {
    const alias = checkName(e.as, '@import name', lang);
    if (!('unit' in e)) defineData(ctx, alias, routeStub(e.route, alias));
    else if (units.has(e.unit)) defineData(ctx, alias, realTarget(e.unit, e.name));
    else {
      const stub = unitStub(e.unit, e.name, e.route, alias);
      defineData(ctx, alias, stub);
      if (keeps) importers.set(e.unit, [...(importers.get(e.unit) || []), { ctx, alias, name: e.name, stub }]);
    }
  }
}

function defineData(ctx, k, v) {
  Object.defineProperty(ctx, k, { value: v, writable: true, configurable: true, enumerable: true });
}

function exportLookup(unit, name) {
  let get = unit.get.get(name);
  if (!get) {
    get = IDENT.test(name) && !RESERVED.has(name)
      ? new vm.Script(`(() => ${name})`).runInContext(unit.ctx)
      : () => {
          if (!(name in unit.ctx)) throw new ReferenceError(`${name} is not defined`);
          return unit.ctx[name];
        };
    unit.get.set(name, get);
  }
  return get();
}

// The block replaced this global with its own (a `function fetch`): no longer the forwarding accessor.
function replacedGlobal(ctx, k) {
  return NODE_NAMES.has(k) && Object.getOwnPropertyDescriptor(ctx, k)?.get === undefined;
}

// Whether `n`, which is `v`, is JavaScript's or Node's own name (`escape`, `fetch`), not one that the block declares.
function languagesOwn(ctx, before, n, v) {
  const declared = before.has(n) ? replacedGlobal(ctx, n) : Object.hasOwn(ctx, n);
  return !declared && v === vm.runInContext('globalThis', ctx)[n];
}

const exportEntry = (n, v) => (typeof v === 'function' ? { name: n, kind: 'func' } : { name: n, kind: 'value', value: encodeValue(v, n) });

function exportReply(unit, before, requested) {
  const exports = [];
  const missing = [];
  const seen = new Set();
  for (const n of requested) {
    if (n === '*' || seen.has(n)) continue;
    let v;
    let found = true;
    try {
      v = exportLookup(unit, n);
    } catch (e) {
      if (!(e && e.name === 'ReferenceError')) throw e;
      found = false;
    }
    // `module.exports = { n }`, as a CommonJS file exports it: called on that object, as a module's (13.5).
    const self = unit.ctx.module?.exports;
    if (holds(self, n) && (!found || languagesOwn(unit.ctx, before, n, v))) {
      unit.get.set(n, Object.assign(() => self[n], { self }));
      v = self[n];
    } else if (!found) {
      missing.push(n);
      continue;
    }
    seen.add(n);
    exports.push(exportEntry(n, v));
  }
  if (requested.includes('*')) {
    for (const k of Object.getOwnPropertyNames(unit.ctx)) {
      if ((before.has(k) && !replacedGlobal(unit.ctx, k)) || seen.has(k) || k.startsWith('_') || !k.isWellFormed()) continue;
      let v;
      try {
        v = unit.ctx[k];
      } catch {
        continue;
      }
      if (typeof v === 'function') exports.push(exportEntry(k, v));
    }
  }
  return { value: null, exports, missing };
}

function isThenable(v) {
  try {
    return v !== null && (typeof v === 'object' || typeof v === 'function') && typeof v.then === 'function';
  } catch {
    return false;
  }
}

function settle(v, k, what) {
  // Now, or once a thenable settles; only an outermost request can wait (9.8).
  if (!isThenable(v)) return k(v);
  if (stack.length !== 1) {
    Promise.resolve(v).catch(() => {});
    throw new Fail('Error', `${what} during a nested cross-language call; only an outermost call can be awaited: await it in JavaScript itself, or return a value, not a Promise`);
  }
  return Promise.resolve(v).then(k);
}

// `let v = @js { {a: 1} }`: at the start of the code JavaScript reads `{` as a block of code (and
// `a:` as a label), so the value would quietly be 1, or a SyntaxError for `{"a": 1}` (DOCS 4).
// A key is any JavaScript identifier, `{şehir: 1}` and `{城市: 1}` too.
const OBJECT_START = /^\s*\{\s*(?:\}|\.\.\.|(?:[\p{ID_Start}$_][\p{ID_Continue}$‌‍]*|"(?:[^"\\\n]|\\.)*"|'(?:[^'\\\n]|\\.)*'|\d+)\s*[:,}])/u;

function objectBraces(src, m) {
  let at = OBJECT_START.test(src) ? src.indexOf('{') : -1;
  let message = `an object as the block's value needs parentheses, as in @${m.lang} { ({a: 1}) }: at its start, JavaScript reads { as a block of code`;
  if (at < 0) {
    message = 'an object at the start of a statement needs parentheses, as in ({a: 1}): JavaScript reads { there as a block of code';
    // The last line of a block of several, after a statement that ended: `{city: "Izmir"}` is a
    // block with a label there too.
    const lines = src.split('\n');
    const last = lines.findLastIndex((l) => l.trim());
    const prev = lines.slice(0, last).findLastIndex((l) => l.trim());
    if (prev < 0 || !OBJECT_START.test(lines[last]) || !/[;}\p{ID_Continue}$'"`]$/u.test(lines[prev].trimEnd())) return;
    at = lines.slice(0, last).join('\n').length + 1 + lines[last].indexOf('{');
  }
  const lineIdx = src.slice(0, at).split('\n').length - 1;
  const col = at - (src.lastIndexOf('\n', at - 1) + 1) + 1;
  const err = new SyntaxError(message);
  const [line, cp] = realPosition(m.file, m.line + lineIdx, col);
  err.v2Frame = { file: m.file, line, col: cp, func: null };
  throw err;
}

// A block's last line that starts with ( [ or ` continues the line above, as JavaScript reads it:
// `let a = 1` then `[a, 2]` is `1[a, 2]`, and the block's value is something else (DOCS 4).
function joinedLines(src, m) {
  const lines = src.split('\n');
  const last = lines.findLastIndex((l) => l.trim());
  const prev = lines.slice(0, last).findLastIndex((l) => l.trim());
  if (prev < 0) return;
  const start = lines[last].trimStart();
  const end = lines[prev].trimEnd().slice(-1);
  if (!'([`'.includes(start[0]) || !/[\w$)\]'"`]/.test(end)) return;
  const err = new SyntaxError(`JavaScript reads this line as part of the one above, as in a(…) or a[…]: end the line above with ;`);
  const [line, cp] = realPosition(m.file, m.line + last, lines[last].length - start.length + 1);
  err.v2Frame = { file: m.file, line, col: cp, func: null };
  throw err;
}

function doLoad(m) {
  const src = m.lang === 'ts' ? stripTypes(m.source, m) : m.source;
  rememberSource(m.file, m.line, m.source); // stripping keeps every UTF-16 offset (12.6)
  if (m.kind === 'action' && m.want_value) {
    objectBraces(src, m);
    joinedLines(src, m);
  }
  const ctx = newContext(m.file, m.source);
  for (const [k, v] of Object.entries(m.args)) defineData(ctx, checkName(k, 'block arg', m.lang), decoded(m, v));
  bindImports(ctx, m.imports || [], m.kind !== 'action', m.lang);
  const script = compileOrExplain(src, m);
  const before = new Set(Object.getOwnPropertyNames(ctx));
  const readBefore = reads();
  let ran;
  try {
    ran = script.runInContext(ctx);
  } catch (e) {
    if (m.lang === 'ts') castHint(e, m.source);
    throw e;
  }
  const readsMore = m.kind === 'action' && stack.length === 1 && !isThenable(ran) && reads() > readBefore;
  return settle(readsMore ? readOn(readBefore).then(() => ran) : ran, (v) => {
    if (m.kind === 'action') return { value: m.want_value ? encodeValue(v, 'value') : null, exports: [], missing: [] };
    const unit = { ctx, get: new Map() };
    const reply = exportReply(unit, before, m.exports);
    unit.kinds = new Map(reply.exports.map((e) => [e.name, e.kind]));
    if (reply.missing.length === 0) units.set(m.unit, unit);
    return reply;
  }, "the block's value is a Promise");
}

// `<number>a`: TypeScript's old cast, which type stripping leaves as code, where it reads as
// comparisons with a name nothing defines (`5 < number > a`).
function castHint(e, source) {
  const name = e && e.name === 'ReferenceError' ? /^([\p{L}\p{N}_$]+) is not defined$/u.exec(String(e.message)) : null;
  if (name && new RegExp(`<\\s*${name[1].replace(/\$/g, '\\$')}\\s*>`, 'u').test(source)) {
    errorHints.set(e, "TypeScript's <T>x cast is code to Node, not a type it removes: write x as T");
  }
}

function doInit(m) {
  if (Array.isArray(m.argv)) process.argv = [process.argv[0], ...m.argv]; // as in a script that Node runs
  const given = m.terminals !== null && typeof m.terminals === 'object' ? m.terminals : {};
  for (const [name, w] of [['stdout', stdoutStream], ['stderr', stderrStream]]) {
    const size = given[name];
    if (Array.isArray(size) && size.length === 2 && size.every((n) => Number.isInteger(n) && n >= 0)) {
      terminals[name] = size;
      seeTerminal(w, size);
    }
  }
  if (m.stdin) stdinFn = { fn: m.stdin.id };
  return { value: null };
}

function moduleReply(unit, names) {
  const mod = unit.mod;
  const nothing = mod === null || mod === undefined;
  if (names === null || names === undefined) return { value: nothing ? null : handleTag(mod), exports: [], missing: [] };
  const exports = [];
  const missing = [];
  const seen = new Set();
  for (const n of names) {
    if (typeof n !== 'string' || !n.isWellFormed() || seen.has(n)) continue;
    seen.add(n);
    const r = moduleAttr(mod, n);
    if (r) exports.push(exportEntry(n, r[0]));
    else missing.push(n);
  }
  if (!missing.length) return { value: null, exports, missing };
  // What it has, for V2's did-you-mean (9.4, 13.5): its own names and its default export's.
  const own = (o) => (o !== null && (typeof o === 'object' || typeof o === 'function') ? Object.keys(o) : []);
  let keys = [];
  try {
    keys = [...new Set([...own(mod), ...own(nothing ? null : mod.default)])];
  } catch {} // a Proxy that refuses
  const reply = { value: null, exports, missing, names: keys.filter((k) => !k.startsWith('_') && k.isWellFormed()).sort().slice(0, 5000) };
  // A dual package: what require loaded may lack what its ES module build has (9.4, 13.5).
  let esm = null;
  try {
    esm = importBuild(unit.spec, unit.file);
  } catch {} // a package.json that can't be read gives no hint
  if (esm) {
    reply.hint = wellFormed(`V2 loaded ${unit.file}, the package's "require" build, as require() does; its "import" build, ${esm}, is loaded with import(), which a @js block can do: async function load() { return await import(${JSON.stringify(unit.spec)}) }, then @export load and call load()`);
  }
  return reply;
}

// A package name, as require takes it from npm (not a path, a URL or Node's own module).
const isBare = (spec) => typeof spec === 'string' && !/^(?:\.|\/|node:|file:)/.test(spec) && !Module.builtinModules.includes(spec);

// The conditions Node's import() matches in a package's `exports`.
const IMPORT_CONDITIONS = new Set(['node', 'import', 'module-sync', 'node-addons', 'default']);

function importBuild(spec, file) {
  // The file the package's `exports` give import() for `spec`, when that isn't `file`, the one
  // require loaded (13.5); else null. The package.json is the first above `file` with the
  // package's name (a build's folder may have one of its own).
  if (!isBare(spec) || typeof file !== 'string') return null;
  const parts = /^((?:@[^/]+\/)?[^/]+)(.*)$/.exec(spec);
  if (!parts) return null;
  for (let dir = path.dirname(file); ; ) {
    let pkg = null;
    try {
      pkg = JSON.parse(fs.readFileSync(path.join(dir, 'package.json'), 'utf8'));
    } catch {}
    if (pkg !== null && typeof pkg === 'object' && pkg.name === parts[1]) {
      const target = exportsTarget(pkg.exports, '.' + parts[2], IMPORT_CONDITIONS);
      if (typeof target !== 'string' || !target.startsWith('./')) return null;
      const esm = path.resolve(dir, target);
      return fs.existsSync(esm) && fs.realpathSync(esm) !== fs.realpathSync(file) ? esm : null;
    }
    const up = path.dirname(dir);
    if (up === dir) return null;
    dir = up;
  }
}

function exportsTarget(exports, sub, conditions) {
  // The target a package's `exports` give `sub` (`.`, `./x`) under `conditions`, as Node reads
  // them: a subpath or a one-`*` pattern (the longest prefix first), then conditions in order;
  // undefined or null when none.
  if (exports === undefined || exports === null) return undefined;
  const sugar = typeof exports !== 'object' || Array.isArray(exports) || !Object.keys(exports).some((k) => k.startsWith('.'));
  const map = sugar ? { '.': exports } : exports;
  let target = Object.hasOwn(map, sub) ? map[sub] : undefined;
  let star = null;
  if (target === undefined) {
    let best = -1;
    for (const k of Object.keys(map)) {
      const i = k.indexOf('*');
      if (i < 0 || k.indexOf('*', i + 1) >= 0 || i <= best) continue;
      const [pre, post] = [k.slice(0, i), k.slice(i + 1)];
      if (sub.length >= k.length - 1 && sub.startsWith(pre) && sub.endsWith(post)) {
        [best, target, star] = [i, map[k], sub.slice(pre.length, sub.length - post.length)];
      }
    }
  }
  const pick = (t) => {
    if (typeof t === 'string') return t;
    if (Array.isArray(t)) return t.map(pick).find((r) => typeof r === 'string');
    if (t === null || typeof t !== 'object') return t === null ? null : undefined;
    for (const [k, v] of Object.entries(t)) {
      if (!conditions.has(k)) continue;
      const r = pick(v);
      if (r !== undefined) return r;
    }
    return undefined;
  };
  const r = pick(target);
  return typeof r === 'string' && star !== null ? r.split('*').join(star) : r;
}

// A bare name is loaded once per run, from the first importer's folder (13.5): a later importer
// whose folder resolves it to another file is told, once for each such file.
function otherCopy(u, m) {
  if (!u.dirs || !isBare(m.name)) return;
  const dir = path.dirname(m.from);
  if (u.dirs.has(dir)) return;
  u.dirs.add(dir);
  let here;
  try {
    here = Module.createRequire(m.from).resolve(m.name);
  } catch {
    return; // not found from there: the import works, a block's require would not
  }
  if (here === u.file || u.noted.has(here)) return;
  u.noted.add(here);
  const shown = /^[A-Za-z0-9_]+$/.test(m.name) ? `js.${m.name}` : `js."${m.name}"`;
  writeOut('stderr', wellFormed(`note: ${shown} from ${dir} resolves to ${here}, but this run already loaded ${u.file}: a package is loaded once per run (DOCS 7)\n`));
}

function doModule(m) {
  // A module unit (13.5): loaded once per unit through require (ES modules too), then the names
  // asked for.
  const u = units.get(m.unit);
  if (u) {
    otherCopy(u, m);
    return moduleReply(u, m.names);
  }
  const req = Module.createRequire(m.from);
  let file;
  const loaded = (mod) => {
    const unit = { mod, spec: m.name, file, dirs: new Set([path.dirname(m.from)]), noted: new Set() };
    units.set(m.unit, unit);
    return moduleReply(unit, m.names);
  };
  try {
    file = req.resolve(m.name);
  } catch (e) {
    // Not found: resolving looks only for the module asked for, not the ones it requires.
    if (e && NOT_FOUND.has(e.code)) throw builtinMember(m.name) || new Fail('ImportError', String(e.message).split('\n')[0]);
    throw e;
  }
  let mod;
  try {
    mod = req(m.name);
  } catch (e) {
    // Top-level await in the module or its ES module graph; when a CommonJS module it loads
    // requires one, that module has already run: Node 24 names it on a "From" line, and before
    // that (Node 22) its code is on the error's stack.
    const from = /\n\s*From (.*\S)\s*(\n|$)/.exec(String(e && e.message));
    const ran = from ? from[1] !== m.from : frames(e).length > 0;
    if (e && e.code === 'ERR_REQUIRE_ASYNC_MODULE' && !ran) {
      return settle(import(url.pathToFileURL(file).href), loaded, `the module '${m.name}' uses top-level await, so its import is a Promise`);
    }
    if (e && e.name === 'SyntaxError') {
      try {
        e.v2Frame = syntaxFrame(e, file) || e.v2Frame;
      } catch {} // a frozen error keeps the frames it has
    }
    loadHint(e, m.name);
    throw e;
  }
  return loaded(mod);
}

function builtinMember(name) {
  // `js.path.join`: a member of one of Node's built-in modules named as a module (13.5). Loading
  // a built-in runs no package's code, so the member is looked up there, with the warning a
  // deprecated or experimental one would print (punycode, sqlite) held back; null for a name that
  // isn't a built-in's.
  const dot = name.lastIndexOf('.');
  const head = name.slice(0, dot);
  const last = name.slice(dot + 1);
  if (dot <= 0 || !Module.isBuiltin(head)) return null;
  const warn = process.emitWarning;
  let v;
  try {
    process.emitWarning = () => {};
    v = require(head)[last];
  } catch {
    return null;
  } finally {
    process.emitWarning = warn;
  }
  if (v === undefined) return new Fail('ImportError', `'${head}' is Node's built-in module, and has no '${last}'`);
  const fail = new Fail('ImportError', `'${name}' is ${typeof v === 'function' ? 'a function' : 'a value'} in Node's module ${head}, not a module`);
  const ident = /^[A-Za-z_]\w*$/;
  if (ident.test(last)) errorHints.set(fail, `import ${last} from js.${ident.test(head) ? head : JSON.stringify(head)}`);
  return fail;
}

function syntaxFrame(e, file) {
  // Where a SyntaxError from loading `file` is (13.5, 12.6): the `file:line` Node puts first on the
  // stack, above the line and a caret (a CommonJS or TypeScript file); else, for an ES module,
  // whose error carries no location, what `node --check` says about the file itself.
  const at = (text) => {
    const lines = String(text).split(/\r?\n/);
    const m = /^(.+):(\d+)$/.exec(lines[0] || '');
    if (!m || /^[A-Za-z]*Error\b/.test(lines[0])) return null;
    const caret = lines.findIndex((l, i) => i > 0 && /^\s*\^+\s*$/.test(l));
    const file = m[1].startsWith('file://') ? url.fileURLToPath(m[1]) : m[1];
    return { file: wellFormed(file), line: Number(m[2]), col: caret > 0 ? lines[caret].indexOf('^') + 1 : null, func: null };
  };
  const found = at(e.stack);
  if (found) return found;
  // Node 22.13 to 22.17 report a TypeScript file as they report @ts blocks (12.5): a snippet of
  // numbered lines and a caret, under a first line `  x what`, which becomes the message.
  const snippet = /\.[cm]?ts$/i.test(file) && snippetPosition(String(e.message));
  if (snippet) {
    const what = /^\s*[x×] (.+)$/m.exec(String(e.message));
    if (what) e.message = e.code ? `${what[1].trim()} (${e.code})` : what[1].trim();
    const text = fs.readFileSync(file, 'utf8').split('\n')[snippet[0] - 1] ?? '';
    return { file: wellFormed(file), line: snippet[0], col: codePointAtWidth(text, snippet[1], 4), func: null };
  }
  if (!/\.(?:m?js|cjs)$/i.test(file)) return null;
  const r = require('child_process').spawnSync(process.execPath, ['--check', file], { encoding: 'utf8', timeout: 10000 });
  return r.status ? at(r.stderr) : null;
}

const NOT_FOUND = new Set(['MODULE_NOT_FOUND', 'ERR_PACKAGE_PATH_NOT_EXPORTED', 'ERR_UNKNOWN_BUILTIN_MODULE']);

// ---------------------------------------------------------------------------------------------
// Handles: calls and operations (9.5, 11.3-11.5)

function handleEntry(hid) {
  const entry = handles.get(hid);
  if (!entry) throw new Fail('ProtocolError', `unknown handle id ${hid}`);
  return entry;
}

// Natives that are functions first: calling them converts rather than constructs (11.3). Every
// block has its own realm, so they are recognized by name and native code, not identity.
const PLAIN_NATIVES = new Set(['Number', 'String', 'Boolean', 'Symbol', 'BigInt']);
const NATIVE_CODE = /\{\s*\[native code\]\s*\}\s*$/;
// A function's source, by Node's own toString: a library may put another one there.
const sourceOf = Function.prototype.call.bind(Function.prototype.toString);

function isNative(f) {
  return typeof f === 'function' && NATIVE_CODE.test(sourceOf(f));
}

// Whether a function's source starts with `class`, which can't change: found once per function,
// as a function's source can be long.
const IS_CLASS = new WeakMap();

function isClass(f) {
  let known = IS_CLASS.get(f);
  if (known === undefined) {
    known = /^class[\s{]/.test(sourceOf(f));
    IS_CLASS.set(f, known);
  }
  return known;
}

function isConstructor(f) {
  // A class, or a function whose prototype has own properties besides `constructor` (ES5
  // constructors such as EventEmitter, natives such as Map and Date) (11.3).
  if (typeof f !== 'function' || (PLAIN_NATIVES.has(f.name) && isNative(f))) return false;
  if (isClass(f)) return true;
  let p;
  try {
    p = f.prototype;
  } catch {
    return false;
  }
  if (p === null || (typeof p !== 'object' && typeof p !== 'function')) return false;
  return Reflect.ownKeys(p).some((k) => k !== 'constructor');
}

function invoke(f, self, args) {
  return isConstructor(f) ? Reflect.construct(f, args) : Reflect.apply(f, self, args);
}

// `import js.chalk as chalk`: an ES module's namespace, whose default export has what was called
// (`chalk.red`), or is the function (`slugify(...)`), says how to reach it (13.5).
const isNamespace = (o) => o !== null && typeof o === 'object' && Object.prototype.toString.call(o) === '[object Module]';

function notAFunction(obj, name) {
  const d = isNamespace(obj) ? obj.default : undefined;
  if (name === undefined && typeof d === 'function') {
    return new TypeError("the module is not a function, but its default export is: call it through .default, as in m.default(…), or import it with import default as f from …");
  }
  if (name !== undefined && d !== null && (typeof d === 'object' || typeof d === 'function') && typeof d[name] === 'function') {
    return new TypeError(`${name} is not a function of the module itself, but of its default export: write m.default.${name}(…), or import the default export with import default as m from …`);
  }
  return new TypeError(`${name === undefined ? typeName(obj) : name} is not a function`);
}

function doCall(m) {
  const target = m.target || {};
  const args = (m.args || []).map((a) => decoded(m, a));
  let name;
  let result;
  if ('unit' in target) {
    const u = units.get(target.unit);
    if (!u) throw new Fail('ProtocolError', `unknown unit ${target.unit}`);
    name = target.name;
    const [f, self] = unitAttr(u, name);
    if (typeof f !== 'function') throw new TypeError(`${name} is not a function`);
    result = invoke(f, self, args);
  } else if ('h' in target) {
    const obj = handleEntry(target.h).obj;
    const method = 'method' in target;
    const f = method ? obj[target.method] : obj;
    name = method ? target.method : (typeof obj === 'function' && obj.name) || typeName(obj);
    if (typeof f !== 'function') throw notAFunction(obj, target.method);
    result = invoke(f, method ? obj : undefined, args);
  } else {
    throw new Fail('ProtocolError', "a call target V2's JavaScript adapter does not serve");
  }
  return settle(result, (v) => ({ value: encodeValue(v, 'value') }), `'${name}' returned a Promise`);
}

// One bound function per (object, method), so `let f = h.m; f()` keeps `this` (11.3).
const boundMethods = new WeakMap();

function boundMethod(obj, f) {
  const make = () => new Proxy(f, { apply: (t, _this, args) => Reflect.apply(t, obj, args) });
  if (obj === null || (typeof obj !== 'object' && typeof obj !== 'function')) return make();
  let inner = boundMethods.get(obj);
  if (!inner) boundMethods.set(obj, (inner = new WeakMap()));
  let p = inner.get(f);
  if (!p) inner.set(f, (p = make()));
  return p;
}

function inheritsObjectToString(obj) {
  // Whether toString comes from some realm's Object.prototype (a root prototype).
  let p = obj;
  while (p !== null && p !== undefined) {
    if (Object.prototype.hasOwnProperty.call(p, 'toString')) return Object.getPrototypeOf(p) === null;
    p = Object.getPrototypeOf(p);
  }
  return true;
}

function strOf(obj) {
  if (typeof obj === 'function' || (obj !== null && typeof obj === 'object' && inheritsObjectToString(obj))) {
    return util.inspect(obj, { depth: 2, breakLength: Infinity });
  }
  return String(obj);
}

function floatText(x) {
  // V2's str() of a float: Rust's shortest form (`1e21`, `0.0001`, `1e-5`, `2.0`) (5.10).
  if (Number.isNaN(x)) return 'nan';
  if (!Number.isFinite(x)) return x > 0 ? 'inf' : '-inf';
  if (x === 0) return Object.is(x, -0) ? '-0.0' : '0.0';
  const a = Math.abs(x);
  if (a >= 1e16 || a < 1e-4) return x.toExponential().replace('e+', 'e');
  const t = String(x);
  return t.includes('.') ? t : t + '.0';
}

function keyText(k, mapping) {
  if (typeof k === 'string') return surrogateCheck(k);
  if (k === null || k === undefined) return 'null';
  if (typeof k === 'boolean') return k ? 'true' : 'false';
  if (typeof k === 'number') return Number.isInteger(k) && k >= -(2 ** 63) && k < 2 ** 63 ? BigInt(k).toString() : floatText(k);
  if (typeof k === 'bigint' && k >= I64_MIN && k <= I64_MAX) return k.toString();
  throw new Fail('MarshalError', `to_data(): can't convert ${typeName(mapping)} to V2 data (key of type ${typeName(k)})`);
}

function toV2(x, depth = 0, open = new ValueWalk()) {
  // `op value`: the object as plain data, converted here (11.5). `depth` is the level the value
  // would sit at, so a container at 256 or deeper is too deep, as for the host (10.5).
  if (x === undefined || x === null || typeof x === 'boolean' || typeof x === 'number' || typeof x === 'string') return encode(x, depth, open);
  if (typeof x === 'bigint') {
    if (x < I64_MIN || x > I64_MAX) throw new Fail('MarshalError', "to_data(): can't convert bigint to V2 data (it needs more than 64 bits): pass it as text, as in @js(h) { h.toString() }");
    return encode(x);
  }
  if (util.types.isUint8Array(x)) return encode(x, depth, open);
  if (isV2Function(x) || x instanceof V2Error) return encode(x, depth, open); // V2's own values (10.7)
  if (depth >= MAX_DEPTH) throw new Fail('MarshalError', `to_data(): value nested deeper than ${MAX_DEPTH} levels`);
  const isMap = util.types.isMap(x);
  const isSet = util.types.isSet(x);
  // A typed array (Float64Array, ...) is a list of its numbers; Uint8Array is bytes, above.
  const list = Array.isArray(x) || isSet || util.types.isTypedArray(x);
  if (isMap || list || (typeof x === 'object' && isPlainObject(x))) {
    if (open.has(x)) throw new Fail('MarshalError', `to_data(): can't convert a ${typeName(x)} that contains itself`);
    const keys = isMap || list ? null : Object.keys(x);
    open.spend(2 * (keys ? keys.length : isMap || isSet ? x.size : x.length));
    open.add(x);
    if (depth === 0) open.base = x;
    try {
      if (list) return Array.from(x, (v) => toV2(v, depth + 1, open));
      const pairs = [];
      const seen = new Set();
      const entries = isMap ? x.entries() : keys.map((k) => [k, x[k]]);
      for (const [k, v] of entries) {
        const key = keyText(k, x);
        if (seen.has(key)) throw new Fail('MarshalError', `to_data(): can't convert ${typeName(x)} to V2 data (two keys become "${key}")`);
        seen.add(key);
        pairs.push([key, toV2(v, depth + 1, open)]);
      }
      orderedPending = true;
      const out = new OrderedPairs(pairs);
      return seen.has('$v2') ? { $v2: 'dict', v: out } : out;
    } finally {
      open.delete(x);
    }
  }
  for (const hook of ['to_dict', 'tolist']) {
    const f = x[hook];
    if (typeof f === 'function') {
      // The object stays on the path, so a hook that returns it (or holds it) is a cycle.
      if (open.has(x)) throw new Fail('MarshalError', `to_data(): can't convert a ${typeName(x)} that contains itself`);
      if (open.hooks >= MAX_DEPTH) throw new Fail('MarshalError', `to_data(): value nested deeper than ${MAX_DEPTH} levels`);
      open.add(x);
      open.hooks += 1;
      if (depth === 0) open.chain.push(hook);
      try {
        return toV2(Reflect.apply(f, x, []), depth, open);
      } finally {
        open.hooks -= 1;
        if (depth === 0) open.chain.pop();
        open.delete(x);
      }
    }
  }
  // A way that works for this object: a date's ISO text, an ArrayBuffer's bytes, what an iterable gives,
  // the text of one with no fields (a URL), else its own fields.
  // Blocks make their values in a context of their own (14.1), where instanceof Date fails.
  let form = (v) => `({ ...${v} })`;
  if (util.types.isDate(x)) form = (v) => `${v}.toISOString()`;
  else if (util.types.isAnyArrayBuffer(x)) form = (v) => `new Uint8Array(${v})`;
  else if (typeof x[Symbol.iterator] === 'function') form = (v) => `[...${v}]`;
  else if (!Object.keys(x).length && !inheritsObjectToString(x)) form = (v) => `String(${v})`;
  if (depth === 0 && open.chain.length === 0) {
    throw new Fail('MarshalError', `to_data(): can't convert ${typeName(x)} to V2 data: make plain data of it in a block first, as in @js(h) { ${form('h')} }`);
  }
  throw new Fail('MarshalError', itemMessage(x, form, depth, open));
}

function onlySuchItems(b, name) {
  // Whether each item of `b` has the type `name`: what fits one converts them all.
  const items = util.types.isMap(b) ? b.values() : Array.isArray(b) || util.types.isSet(b) ? b : Object.values(b);
  return [...items].every((v) => typeName(v) === name);
}

function itemMessage(x, form, depth, open) {
  // to_data's message for a node that can't convert and isn't the object asked for: an item of it,
  // or what its to_dict() or tolist() gave. The block it names converts the object item by item.
  // "has the type X": no article to pick for X (a URL, an Event).
  const name = typeName(x);
  const src = 'h' + open.chain.map((c) => `.${c}()`).join('');
  let how;
  if (depth === 0) {
    how = form(src);
  } else if (depth === 1 && open.hooks === open.chain.length && onlySuchItems(open.base, name)) {
    const b = open.base;
    if (util.types.isMap(b)) how = `Object.fromEntries([...${src}].map(([k, v]) => [k, ${form('v')}]))`;
    else if (Array.isArray(b) || util.types.isSet(b)) how = `[...${src}].map((x) => ${form('x')})`;
    else how = `Object.fromEntries(Object.entries(${src}).map(([k, v]) => [k, ${form('v')}]))`;
  } else {
    return `to_data(): an item inside h has the type ${name}: make plain data of h in a block first, with ${form('x')} for each such item x`;
  }
  return `to_data(): ${depth ? 'an item of h' : src} has the type ${name}: make plain data of it in a block first, as in @js(h) { ${how} }`;
}

function isEager(obj) {
  // Iterating it runs no user code, so `next` may return many items (11.4): a built-in
  // container whose iteration methods are the built-in ones (a subclass may override them).
  if (typeof obj === 'string') return true;
  if (!(Array.isArray(obj) || ArrayBuffer.isView(obj) || util.types.isMap(obj) || util.types.isSet(obj))) return false;
  return isNative(obj[Symbol.iterator]) && (!util.types.isMap(obj) || isNative(obj.entries));
}

const pendingItems = new Map(); // iterator handle id -> items taken but not sent yet (11.4)

function doOp(m) {
  const entry = handleEntry(m.h);
  const obj = entry.obj;
  switch (m.op) {
    case 'getattr': {
      const v = obj[m.name];
      return { value: encodeValue(typeof v === 'function' && !isConstructor(v) ? boundMethod(obj, v) : v, 'value') };
    }
    case 'setattr':
      obj[m.name] = decoded(m, m.value);
      return { value: null };
    case 'getitem': {
      const k = decode(m.key);
      return { value: encodeValue(util.types.isMap(obj) ? obj.get(k) : obj[k], 'value') };
    }
    case 'setitem': {
      const k = decode(m.key);
      const v = decoded(m, m.value);
      if (util.types.isMap(obj)) obj.set(k, v);
      else obj[k] = v;
      return { value: null };
    }
    case 'len': {
      const length = obj.length;
      const size = typeof length === 'number' ? null : obj.size;
      const n = typeof length === 'number' ? length : typeof size === 'number' ? size : null;
      if (n === null) throw new TypeError('object has no length');
      if (!Number.isSafeInteger(n) || n < 0) throw new TypeError(`object has an invalid length (${n})`);
      return { value: n };
    }
    case 'str':
      return { value: wellFormed(strOf(obj)) };
    case 'value':
      return { value: toV2(obj) };
    case 'iter': {
      const mapping = util.types.isMap(obj);
      let it;
      if (mapping) it = obj.entries();
      else {
        const f = obj == null ? undefined : obj[Symbol.iterator];
        if (typeof f !== 'function') throw new TypeError(`${typeName(obj)} is not iterable`);
        it = Reflect.apply(f, obj, []);
      }
      const tag = handleTag(it);
      handles.get(tag.id).batch = isEager(obj);
      return { value: { it: tag, mapping } };
    }
    case 'next': {
      // Items one at a time at their real depth; one that fails, or would make the reply too
      // big, waits for the next call so the items before it still arrive (11.4).
      const n = entry.batch ? Math.max(1, Number(m.n) || 1) : 1;
      let pending = pendingItems.get(m.h);
      if (!pending) pendingItems.set(m.h, (pending = []));
      const items = [];
      let done = false;
      let size = 0;
      while (items.length < n) {
        let x;
        if (pending.length) x = pending.shift();
        else {
          const r = obj.next();
          if (r === null || (typeof r !== 'object' && typeof r !== 'function')) throw new TypeError(`Iterator result ${String(r)} is not an object`);
          if (r.done) {
            done = true;
            break;
          }
          x = r.value;
        }
        const mark = counted.length;
        let j;
        try {
          j = encodeValue(x, 'item', 2); // inside {"items": [...]} an item sits two levels down
        } catch (e) {
          if (!(e instanceof Fail) || !items.length) throw e;
          rollbackCounts(mark);
          pending.unshift(x);
          break;
        }
        if (n > 1) size += Buffer.byteLength(JSON.stringify(j) || 'null');
        if (items.length && size > LIMIT / 2) {
          rollbackCounts(mark);
          pending.unshift(x);
          break;
        }
        items.push(j);
      }
      if (done) pendingItems.delete(m.h);
      return { value: { items, done } };
    }
  }
  throw new Fail('ProtocolError', `unknown op '${m.op}'`);
}

const HANDLERS = { init: doInit, load: doLoad, module: doModule, call: doCall, op: doOp };

// ---------------------------------------------------------------------------------------------
// The loop (14.2)

const plainErr = (id, kind, message) => ({ t: 'err', id, error: { type: kind, message, foreign_type: null, trace: [] } });

function trySend(m, frame) {
  endUnfinished();
  try {
    giveBack();
    send(frame);
    if (m.t === 'load') bindImporters(m.unit);
  } catch (e) {
    rollbackCounts();
    if (m.t === 'load') units.delete(m.unit); // a failed block for V2, so it's gone here too (12.1)
    if (e instanceof TooBig) send(plainErr(m.id, 'MarshalError', tooBigMessage(Number(e.message))));
    else send(plainErr(m.id, 'Error', `the reply could not be sent (${errorName(e)})`));
  }
}

function reply(m, result) {
  trySend(m, { t: 'ret', id: m.id, ...result });
}

function replyError(m, e) {
  rollbackCounts();
  let error;
  try {
    error = serialize(e);
  } catch (e2) {
    rollbackCounts();
    error = plainErr(m.id, 'Error', `the error could not be sent (${errorName(e2)})`).error;
  }
  trySend(m, { t: 'err', id: m.id, error });
}

async function handle(m) {
  // A request; at depth 1 its Promise may be awaited, deeper it can't (9.8).
  const entry = { kind: 'request', id: m.id };
  stack.push(entry);
  over = stdinStream !== null && (stdinStream.destroyed || stdinStream.readableEnded);
  if (stdinStream && !prompts.size && !takers(stdinStream)) {
    // Whatever an earlier block did with it, as an rl.close() or a read(), it is as new but for its encoding.
    stdinStream.emit('data', NONE); // (readline's decoder of keys goes when nobody listens for them)
    stdinStream.readableFlowing = null;
    stdinStream._readableState.reading = hungry = false;
  }
  readAgain(); // for a listener or a read that an earlier block left
  ended = broken = ctrlC = unrefd = false;
  let onDry = null;
  try {
    let result = HANDLERS[m.t](m);
    if (isThenable(result)) {
      const uncaughts = []; // (one may come just after the Promise's value)
      const dry = new Promise((_, reject) => {
        fails = (e) => {
          uncaughts.push(e);
          reject(e);
        };
        const what = m.t === 'load' ? "the block's value" : 'the result';
        const never = () => reject(new Fail('Error', `${what} is a Promise that can never settle: ${ended ? 'standard input has ended, and ' : ''}nothing is left for it to wait on`));
        onDry = () => {
          if (broken) interrupt();
          readsOn ? readsOn.done() : never();
        };
        process.once('beforeExit', onDry);
      });
      result = await Promise.race([result, dry]);
      if (uncaughts.length) throw uncaughts[0];
    }
    reply(m, result);
  } catch (e) {
    replyError(m, e);
  } finally {
    if (onDry) process.removeListener('beforeExit', onDry);
    fails = null;
    stopWaiting();
    stack.splice(stack.lastIndexOf(entry), 1);
  }
}

function handleSync(m) {
  const entry = { kind: 'request', id: m.id };
  stack.push(entry);
  try {
    const result = HANDLERS[m.t](m);
    reply(m, result);
  } catch (e) {
    replyError(m, e);
  } finally {
    stack.pop();
  }
}

function bye() {
  closing = true;
  try {
    drainOut(true);
  } catch {}
  leave();
}

// Frames other than requests and replies.
function dispatchOther(m) {
  if (m.t === 'release') {
    releaseHandles(Array.isArray(m.h) ? m.h : []);
  } else if (m.t === 'bye') {
    bye();
  } else if ('id' in m) {
    send(plainErr(m.id, 'ProtocolError', `unknown frame type '${m.t}'`));
  } else {
    fatal(`an unknown frame type '${m.t}' from V2`);
  }
}

function serveSync(waitId) {
  // A stub's wait (14.2): nested requests are served synchronously until the reply.
  for (;;) {
    const m = recv();
    if (m.t === 'ret' || m.t === 'err') {
      if (m.id !== waitId) fatal(`a reply to request ${m.id}, which V2's adapter is not waiting for`);
      if (m.t === 'ret') {
        try {
          return decoded(m, m.value ?? null);
        } catch (e) {
          if (e instanceof Fail) throw new V2Error(v2Type(e.kind), e.message);
          throw e;
        }
      }
      const error = m.error || {};
      if (error.v2 && typeof error.v2 === 'object') throw decodeTag(error.v2);
      throw new V2Error(v2Type(error.type || 'Error'), error.message || '');
    } else if (Object.prototype.hasOwnProperty.call(HANDLERS, m.t)) {
      handleSync(m);
    } else {
      dispatchOther(m);
    }
  }
}

async function main() {
  send({ t: 'hello', vep: VEP, version: process.versions.node, pid: process.pid, caps: ['modules', 'handles', 'reverse'] });
  for (;;) {
    const m = recv();
    if (m.t === 'ret' || m.t === 'err') fatal(`a reply to request ${m.id}, which V2's adapter is not waiting for`);
    if (Object.prototype.hasOwnProperty.call(HANDLERS, m.t)) {
      await handle(m);
      // One event-loop turn after each outermost reply: timers, finalizers (14.4, 11.9). V8
      // keeps WeakRef targets (every new stub) until the job ends, so a collection for many new
      // stubs comes after the turn, and its finalizers run in one more.
      await new Promise((r) => setImmediate(r));
      if (stubsSinceGc > GC_AFTER) {
        gc();
        await new Promise((r) => setImmediate(r));
        stubsSinceGc = 0;
      }
    } else if (m.t === 'bye') {
      // The end of the run, with no call waiting: what is still to come (timers, promises) runs,
      // as Node runs it after a script, and the worker ends when nothing is left. V2's grace
      // period bounds it; a V2 function called now is an error (9.10, 14.4).
      closing = true;
      try {
        drainOut(true);
      } catch {}
      process.once('beforeExit', leave);
      return;
    } else {
      dispatchOther(m);
    }
  }
}

main().catch((e) => fatal('internal error: ' + (e && e.stack ? e.stack : e)));
