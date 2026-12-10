//! Web Workers: scripts a page runs beside itself, each on a thread of its own with a JavaScript
//! world of its own.
//!
//! A worker shares nothing with its page. The two exchange messages, which cross between the
//! threads as text (see `pack` in `js/dom.js`). A worker has timers, the console and the parts
//! of the web platform that need no page (`crypto`, `URL`, text encoding, events), and no
//! document.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use url::Url;

use crate::js::{self, ConsoleLine, JsError, Value, op};
use crate::script::json_string;

/// What a worker tells its page.
pub enum WorkerEvent {
    /// The worker called `postMessage(...)`: the packed value.
    Message(String),
    /// The worker's script could not be loaded, or threw.
    Error(String),
    /// The worker wrote to the console.
    Console(ConsoleLine),
}

enum ToWorker {
    /// The worker's script (or why it could not be had). Comes first.
    Script {
        source: Result<String, String>,
        module: bool,
    },
    /// The page called `worker.postMessage(...)`: the packed value.
    Message(String),
    Stop,
}

struct Shared {
    /// Set to end the worker, even in the middle of a script.
    stop: Arc<AtomicBool>,
    /// What is still in flight: items sent to the worker that it hasn't dealt with, events it
    /// sent that the page hasn't dealt with, and one more while a timer of its is about to fire.
    busy: AtomicUsize,
    /// The worker's thread has ended.
    done: AtomicBool,
}

/// A page's handle on one of its workers. Dropping it ends the worker.
pub struct Worker {
    tx: mpsc::Sender<ToWorker>,
    shared: Arc<Shared>,
}

impl Worker {
    /// Starts a worker whose script lives at `url`; the script itself follows with
    /// [`Worker::run`]. `tell` is called on the worker's thread with what it has to say.
    pub fn start(engine: js::Engine, url: Url, tell: Box<dyn Fn(WorkerEvent) + Send>) -> Result<Worker, String> {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            stop: Arc::new(AtomicBool::new(false)),
            busy: AtomicUsize::new(0),
            done: AtomicBool::new(false),
        });
        let theirs = shared.clone();
        std::thread::Builder::new()
            .name("lineal-worker".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || run(engine, url, rx, theirs, tell))
            .map_err(|e| format!("A worker could not be started: {e}"))?;
        Ok(Worker { tx, shared })
    }

    /// Gives the worker its script to run.
    pub fn run(&self, source: Result<String, String>, module: bool) {
        self.send(ToWorker::Script { source, module });
    }

    /// Delivers a message from the page.
    pub fn post(&self, data: String) {
        self.send(ToWorker::Message(data));
    }

    fn send(&self, item: ToWorker) {
        self.shared.busy.fetch_add(1, Ordering::SeqCst);
        if self.tx.send(item).is_err() {
            self.shared.busy.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// The page has dealt with one of this worker's events.
    pub fn heard(&self) {
        let mut n = self.shared.busy.load(Ordering::SeqCst);
        while n > 0 {
            match self.shared.busy.compare_exchange(n, n - 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => break,
                Err(now) => n = now,
            }
        }
    }

    /// Whether the worker is in the middle of something (rather than waiting to be spoken to).
    pub fn busy(&self) -> bool {
        !self.shared.done.load(Ordering::SeqCst) && self.shared.busy.load(Ordering::SeqCst) > 0
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        let _ = self.tx.send(ToWorker::Stop);
    }
}

/// Answers a worker's host calls.
struct WorkerHost {
    url: Url,
    started: Instant,
    /// When the worker's timers next need running.
    wake: Option<Instant>,
    /// The worker called `close()`.
    closed: bool,
    /// Its WebAssembly modules and instances.
    wasm: Option<Box<crate::wasm::Wasm>>,
    shared: Arc<Shared>,
    tell: Box<dyn Fn(WorkerEvent) + Send>,
}

impl WorkerHost {
    fn tell(&self, event: WorkerEvent) {
        self.shared.busy.fetch_add(1, Ordering::SeqCst);
        (self.tell)(event);
    }
}

impl js::Host for WorkerHost {
    fn call(&mut self, op: u32, args: &[Value]) -> Result<Value, String> {
        Ok(match op {
            op::NOW => Value::Num(self.started.elapsed().as_secs_f64() * 1000.0),
            op::WAKE => {
                let ms = args.first().and_then(Value::num).unwrap_or(-1.0);
                self.wake = (ms >= 0.0).then(|| Instant::now() + Duration::from_secs_f64(ms.min(1e9) / 1000.0));
                Value::Undefined
            }
            op::LOCATION => Value::Str(self.url.to_string()),
            op::URL_PARSE | op::URL_SET => js::url_call(op, args),
            op::USER_AGENT => Value::Str(crate::net::USER_AGENT.into()),
            op::ROOT => Value::Null,
            op::IN_WORKER => Value::Bool(true),
            op::WORKER_SEND => {
                self.tell(WorkerEvent::Message(args.first().and_then(Value::str).unwrap_or("null").to_owned()));
                Value::Undefined
            }
            op::WORKER_FAIL => {
                self.tell(WorkerEvent::Error(args.first().and_then(Value::str).unwrap_or("").to_owned()));
                Value::Undefined
            }
            op::WORKER_CLOSE => {
                self.closed = true;
                Value::Undefined
            }
            op::WASM_COMPILE..=op::WASM_VALIDATE => crate::wasm::host_call(&mut self.wasm, op, args)?,
            _ => return Err("This is not available in a worker".into()),
        })
    }
}

/// A timer due this soon counts as the worker being busy (it is about to do something).
const SOON: Duration = Duration::from_millis(50);

/// The worker's thread: its JavaScript world, and the loop that feeds it messages and time.
fn run(
    engine: js::Engine,
    url: Url,
    rx: mpsc::Receiver<ToWorker>,
    shared: Arc<Shared>,
    tell: Box<dyn Fn(WorkerEvent) + Send>,
) {
    js::interrupt_when(shared.stop.clone());
    let name = url.to_string();
    let mut host = WorkerHost {
        url,
        started: Instant::now(),
        wake: None,
        closed: false,
        wasm: None,
        shared: shared.clone(),
        tell,
    };
    let mut rt = match js::with_host(&mut host, || (engine.create)()) {
        Ok(rt) => rt,
        Err(e) => {
            js::take_console();
            host.tell(WorkerEvent::Error(format!("A worker's JavaScript could not start: {e}")));
            shared.done.store(true, Ordering::SeqCst);
            return;
        }
    };
    let mut timer_counted = false;
    // Messages that came before the script did wait for it: nobody is listening yet.
    let mut started = false;
    let mut early = std::collections::VecDeque::new();
    while !shared.stop.load(Ordering::SeqCst) && !host.closed {
        let item = match host.wake {
            _ if started && !early.is_empty() => early.pop_front().map(ToWorker::Message),
            Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(item) => Some(item),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(item) => Some(item),
                Err(_) => break,
            },
        };
        let had_item = item.is_some();
        started |= matches!(item, Some(ToWorker::Script { .. }));
        let failure = match item {
            Some(ToWorker::Stop) => break,
            Some(ToWorker::Message(data)) if !started => {
                early.push_back(data);
                continue;
            }
            Some(ToWorker::Script { source: Ok(source), module: false }) => {
                js::with_host(&mut host, || rt.eval(&name, &source)).err()
            }
            Some(ToWorker::Script { source: Ok(source), module: true }) => {
                js::with_host(&mut host, || rt.eval_module(&name, &source)).err()
            }
            Some(ToWorker::Script { source: Err(why), .. }) => {
                Some(JsError::Thrown(format!("The worker's script {name} could not be loaded: {why}")))
            }
            Some(ToWorker::Message(data)) => {
                let code = format!("__lineal.message({})", json_string(&data));
                js::with_host(&mut host, || rt.eval("lineal:glue", &code)).err()
            }
            None => None,
        };
        let mut crashed = false;
        if let Some(error) = failure {
            crashed = matches!(error, JsError::Crashed(_));
            if !shared.stop.load(Ordering::SeqCst) {
                host.tell(WorkerEvent::Error(error.to_string()));
            }
        }
        if !crashed && !shared.stop.load(Ordering::SeqCst) && host.wake.is_some_and(|at| at <= Instant::now()) {
            host.wake = None;
            crashed = matches!(
                js::with_host(&mut host, || rt.eval("lineal:glue", "__lineal.tick()")),
                Err(JsError::Crashed(_))
            );
        }
        for line in js::take_console() {
            host.tell(WorkerEvent::Console(line));
        }
        // Only now is what came in dealt with: whatever it led to has been sent or scheduled.
        let soon = host.wake.is_some_and(|at| at <= Instant::now() + SOON);
        if soon && !timer_counted {
            shared.busy.fetch_add(1, Ordering::SeqCst);
        } else if !soon && timer_counted {
            shared.busy.fetch_sub(1, Ordering::SeqCst);
        }
        timer_counted = soon;
        if had_item {
            shared.busy.fetch_sub(1, Ordering::SeqCst);
        }
        if crashed {
            break;
        }
    }
    // Nothing more will come of whatever was still queued.
    shared.done.store(true, Ordering::SeqCst);
}

#[cfg(all(test, feature = "js-quickjs"))]
mod tests {
    use super::*;

    #[test]
    fn a_worker_stuck_in_a_loop_ends_when_dropped() {
        let engine = js::builtin().expect("an engine");
        let (tx, rx) = mpsc::channel();
        let tell = Box::new(move |event| {
            if let WorkerEvent::Message(data) = event {
                let _ = tx.send(data);
            }
        });
        let worker = Worker::start(engine, Url::parse("https://lineal.test/worker.js").expect("static URL"), tell)
            .expect("a worker thread");
        worker.run(Ok("postMessage('up'); for (;;) {}".into()), false);
        assert_eq!(rx.recv_timeout(Duration::from_secs(30)).as_deref(), Ok("\"up\""));
        assert!(worker.busy());
        let shared = worker.shared.clone();
        drop(worker);
        let deadline = Instant::now() + Duration::from_secs(30);
        while !shared.done.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(shared.done.load(Ordering::SeqCst), "the worker's thread is still running");
    }
}
