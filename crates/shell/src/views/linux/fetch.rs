//! A download that can be paused and resumed, for Linux, where WebKitGTK's downloads can
//! only be cancelled. WebKit starts the download (so the page, redirects and file name are
//! settled), then hands it over: this fetches the file on a thread, into `<name>.part`,
//! renamed when complete. Pausing closes the connection; resuming asks the server for the
//! rest (an HTTP range request), or starts over if the server can't send parts of a file
//! or the file changed meanwhile.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Request {
    pub url: String,
    /// Sent with every request (user agent, referrer...).
    pub headers: Vec<(String, String)>,
    /// The site's cookies, sent only to the host of `url`.
    pub cookie: Option<String>,
    /// Where the finished file goes.
    pub dest: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Progress,
    Paused,
    Done,
    Failed(String),
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub state: State,
    pub received: u64,
    pub total: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Run,
    Pause,
    Cancel,
}

struct Shared {
    command: Command,
    /// Cancelled, done or failed: nothing more is reported.
    finished: bool,
    /// Counts pauses, so a connection is left even if resumed before the thread looked.
    pauses: u64,
    /// The last progress reported, for the reports that pausing and resuming send.
    received: u64,
    total: Option<u64>,
    report: Box<dyn Fn(Progress) + Send>,
}

/// How the UI steers a download, and the one way its state is reported. Pause, resume and
/// cancel report at once, even while the download thread is busy (waiting on a slow
/// server); the thread's reports pass through the same lock and are dropped if they are
/// out of date, so the UI never shows "downloading" for a paused download.
#[derive(Clone)]
pub struct Control(Arc<(Mutex<Shared>, Condvar)>);

impl Control {
    pub fn new(report: impl Fn(Progress) + Send + 'static) -> Control {
        let shared = Shared {
            command: Command::Run,
            finished: false,
            pauses: 0,
            received: 0,
            total: None,
            report: Box::new(report),
        };
        Control(Arc::new((Mutex::new(shared), Condvar::new())))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.0.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Switches from `from` to `to`, reporting `state`; ignored in any other state.
    fn switch(&self, from: Command, to: Command, state: State) {
        let mut s = self.lock();
        if s.finished || s.command != from {
            return;
        }
        s.command = to;
        s.finished = to == Command::Cancel;
        if to == Command::Pause {
            s.pauses += 1;
        }
        (s.report)(Progress {
            state,
            received: s.received,
            total: s.total,
        });
        self.0.1.notify_all();
    }

    pub fn pause(&self) {
        self.switch(Command::Run, Command::Pause, State::Paused);
    }

    pub fn resume(&self) {
        self.switch(Command::Pause, Command::Run, State::Progress);
    }

    pub fn cancel(&self) {
        let from = self.lock().command;
        if from != Command::Cancel {
            self.switch(from, Command::Cancel, State::Cancelled);
        }
    }

    /// Whether the download has run without a pause since `pauses` was read.
    fn running_since(&self, pauses: u64) -> bool {
        let s = self.lock();
        s.command == Command::Run && s.pauses == pauses
    }

    fn pauses(&self) -> u64 {
        self.lock().pauses
    }

    /// Blocks while paused; returns `Run` or `Cancel`.
    fn wait(&self) -> Command {
        let mut s = self.lock();
        while s.command == Command::Pause {
            s = self.0.1.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.command
    }

    /// The download thread's progress: reported while running.
    fn progress(&self, received: u64, total: Option<u64>) {
        let mut s = self.lock();
        if s.finished || s.command != Command::Run {
            return;
        }
        (s.received, s.total) = (received, total);
        (s.report)(Progress {
            state: State::Progress,
            received,
            total,
        });
    }

    /// The download thread left its connection after a pause: reports the exact count.
    fn stopped(&self, received: u64, total: Option<u64>) {
        let mut s = self.lock();
        if s.finished || s.command != Command::Pause {
            return;
        }
        (s.received, s.total) = (received, total);
        (s.report)(Progress {
            state: State::Paused,
            received,
            total,
        });
    }

    /// The connection kept failing: the download pauses itself, to be resumed later.
    fn broke_off(&self, received: u64, total: Option<u64>) {
        let mut s = self.lock();
        (s.received, s.total) = (received, total);
        drop(s);
        self.pause();
    }

    /// Waits up to `time`, less if the download is paused or cancelled meanwhile.
    fn sleep(&self, time: Duration) {
        let s = self.lock();
        let _ = self
            .0
            .1
            .wait_timeout_while(s, time, |s| s.command == Command::Run);
    }

    /// Ends the download with `state` (done or failed), unless it was cancelled first.
    /// `before` runs first (moving the finished file into place), only if not cancelled.
    fn finish(
        &self,
        before: impl FnOnce() -> Result<(), String>,
        state: State,
        received: u64,
        total: Option<u64>,
    ) -> bool {
        let mut s = self.lock();
        if s.finished {
            return false;
        }
        s.finished = true;
        let state = match before() {
            Ok(()) => state,
            Err(e) => State::Failed(e),
        };
        (s.report)(Progress {
            state,
            received,
            total,
        });
        true
    }
}

/// `<dest>.part`, where the file grows until it is complete.
pub fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    dest.with_file_name(name)
}

/// Starts the download on a thread, reporting through `control`: every change of state,
/// and progress about four times a second.
pub fn start(req: Request, control: Control) {
    std::thread::spawn(move || run(&req, &control));
}

const MAX_REDIRECTS: usize = 5;
const REPORT_EVERY: Duration = Duration::from_millis(250);
/// How long (ms) a connection may send nothing before it is replaced. A test lowers it.
static STALL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(15_000);
/// New connections tried in a row before the download pauses (or, with nothing
/// downloaded yet, fails), and the time between them.
const RETRIES: u32 = 3;
const RETRY_AFTER: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 1000 });

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        // Redirects are followed by hand, so cookies never go to another host.
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        // A slow server is left sooner (see `STALL`); these end the abandoned connections.
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .build()
        .into()
}

/// What identifies this version of the file, to resume only the same file.
#[derive(Clone)]
struct Validator {
    etag: Option<String>,
    last_modified: Option<String>,
}

/// What a connection sends the download thread.
enum Msg {
    /// The response's status and the headers that matter.
    Head {
        status: u16,
        content_range: Option<String>,
        content_length: Option<u64>,
        validator: Validator,
    },
    Data(Vec<u8>),
    End,
    Error(String),
}

/// Requests the file from byte `from` on, on a thread of its own: a slow or stalled server
/// then never holds up pausing, resuming or cancelling. The download thread leaves a
/// connection it no longer wants by dropping the receiver; the connection ends at its next
/// read.
fn connect(agent: &ureq::Agent, req: &Request, from: u64) -> mpsc::Receiver<Msg> {
    let (tx, rx) = mpsc::sync_channel(8);
    let (agent, req) = (agent.clone(), req.clone());
    std::thread::spawn(move || {
        let response = match fetch(&agent, &req, from) {
            Ok(r) => r,
            Err(e) => {
                let _ = tx.send(Msg::Error(e));
                return;
            }
        };
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(String::from)
        };
        let head = Msg::Head {
            status: response.status().as_u16(),
            content_range: header("content-range"),
            content_length: header("content-length").and_then(|l| l.trim().parse().ok()),
            validator: Validator {
                etag: header("etag").filter(|e| !e.starts_with("W/")),
                last_modified: header("last-modified"),
            },
        };
        if tx.send(head).is_err() {
            return;
        }
        let mut body = response.into_body().into_reader();
        loop {
            let mut buf = vec![0u8; 64 * 1024];
            let msg = match body.read(&mut buf) {
                Ok(0) => Msg::End,
                Ok(n) => {
                    buf.truncate(n);
                    Msg::Data(buf)
                }
                Err(e) => Msg::Error(e.to_string()),
            };
            let last = !matches!(msg, Msg::Data(_));
            if tx.send(msg).is_err() || last {
                return;
            }
        }
    });
    rx
}

/// The connection's next message, or None once the download was paused (even if resumed
/// since: the connection is then left for a new one) or cancelled. A connection that
/// sends nothing for `STALL_MS` counts as broken.
fn next(rx: &mpsc::Receiver<Msg>, control: &Control, pauses: u64) -> Option<Msg> {
    let waiting = Instant::now();
    loop {
        if !control.running_since(pauses) {
            return None;
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(msg) => return Some(msg),
            Err(mpsc::RecvTimeoutError::Timeout)
                if waiting.elapsed().as_millis()
                    >= u128::from(STALL_MS.load(std::sync::atomic::Ordering::Relaxed)) =>
            {
                return Some(Msg::Error("the server stopped sending".into()));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Some(Msg::Error("the connection closed".into()));
            }
        }
    }
}

/// Whether a response is for the same file as before. Servers behind one address often
/// give the same file different ETags, so the size and date are compared first.
fn same_file(before: &Validator, now: &Validator) -> bool {
    match (
        &before.last_modified,
        &now.last_modified,
        &before.etag,
        &now.etag,
    ) {
        (Some(a), Some(b), _, _) => a == b,
        (_, _, Some(a), Some(b)) => a == b,
        _ => true,
    }
}

fn run(req: &Request, control: &Control) {
    let part = part_path(&req.dest);
    let remove_part = || {
        let _ = fs::remove_file(&part);
    };
    let mut file = match File::create(&part) {
        Ok(f) => f,
        Err(e) => {
            let e = format!("could not create {}: {e}", part.display());
            control.finish(|| Ok(()), State::Failed(e), 0, None);
            return;
        }
    };
    let agent = agent();
    let mut received = 0u64;
    let mut total = None;
    let mut validator: Option<Validator> = None;
    // Connections in a row that failed or stalled before sending anything.
    let mut failures = 0;
    // Ends with an error, unless cancelled meanwhile; the partial file goes either way.
    let fail = |e: String, received, total| {
        control.finish(|| Ok(()), State::Failed(e), received, total);
        remove_part();
    };

    'attempts: loop {
        if control.wait() == Command::Cancel {
            drop(file);
            return remove_part();
        }
        control.progress(received, total);

        let pauses = control.pauses();
        let rx = connect(&agent, req, received);
        // Why this connection ended, when it failed rather than finished.
        let broke: String = 'conn: {
            let (status, content_range, content_length, new_validator) =
                match next(&rx, control, pauses) {
                    Some(Msg::Head {
                        status,
                        content_range,
                        content_length,
                        validator,
                    }) => (status, content_range, content_length, validator),
                    Some(Msg::Error(e)) => break 'conn e,
                    Some(_) => break 'conn "an unexpected answer".into(),
                    // Paused or cancelled.
                    None => {
                        control.stopped(received, total);
                        continue 'attempts;
                    }
                };
            let start = content_range.as_deref().and_then(range_start);
            let size = content_range.as_deref().and_then(range_total);
            let resumed = status == 206
                && received > 0
                && start == Some(received)
                && validator
                    .as_ref()
                    .is_none_or(|v| same_file(v, &new_validator))
                && (size.is_none() || total.is_none() || size == total);
            match status {
                206 if resumed => {}
                // The whole file: the first request, or a server that can't send parts.
                200 | 206 if status == 200 || start == Some(0) => {
                    received = 0;
                    if file
                        .set_len(0)
                        .and_then(|()| file.seek(SeekFrom::Start(0)))
                        .is_err()
                    {
                        drop(file);
                        return fail("could not write the file".into(), 0, total);
                    }
                    total = if status == 206 { size } else { content_length };
                    validator = Some(new_validator);
                }
                // Part of a different file (it changed since): start over.
                206 => {
                    received = 0;
                    total = None;
                    validator = None;
                    continue 'attempts;
                }
                416 if total == Some(received) => {}
                _ => {
                    drop(file);
                    return fail(format!("the server answered {status}"), received, total);
                }
            }

            let mut last_report = Instant::now();
            loop {
                match next(&rx, control, pauses) {
                    Some(Msg::Data(chunk)) => {
                        if let Err(e) = file.write_all(&chunk) {
                            drop(file);
                            return fail(format!("could not write the file: {e}"), received, total);
                        }
                        received += chunk.len() as u64;
                        failures = 0;
                        if last_report.elapsed() >= REPORT_EVERY {
                            last_report = Instant::now();
                            control.progress(received, total);
                        }
                    }
                    Some(Msg::End) if total.is_none_or(|t| received >= t) => {
                        drop(rx);
                        // Written to disk first, outside the lock (a big file takes a while).
                        if let Err(e) = file.flush().and_then(|()| file.sync_all()) {
                            drop(file);
                            return fail(format!("could not save the file: {e}"), received, total);
                        }
                        let save = || {
                            fs::rename(&part, &req.dest)
                                .map_err(|e| format!("could not save the file: {e}"))
                        };
                        let total = total.or(Some(received));
                        if !control.finish(save, State::Done, received, total) {
                            remove_part();
                        }
                        return;
                    }
                    Some(Msg::End) => break 'conn "the server sent less than announced".into(),
                    Some(Msg::Error(e)) => break 'conn e,
                    Some(Msg::Head { .. }) => break 'conn "an unexpected answer".into(),
                    // Paused or cancelled: say so with the exact count, then wait or end.
                    None => {
                        drop(rx);
                        control.stopped(received, total);
                        continue 'attempts;
                    }
                }
            }
        };
        // Leaves the connection before deciding what next.
        drop(rx);
        failures += 1;
        if failures <= RETRIES {
            // Try again on a new connection (what pausing and resuming by hand would do),
            // after a moment.
            control.sleep(RETRY_AFTER);
        } else if received == 0 && validator.is_none() {
            drop(file);
            return fail(broke, received, total);
        } else {
            // Keep what came, to resume later.
            failures = 0;
            control.broke_off(received, total);
        }
    }
}

/// Requests `req.url` from byte `from` on, following redirects by hand.
fn fetch(
    agent: &ureq::Agent,
    req: &Request,
    from: u64,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let first_host = host(&req.url);
    let mut url = req.url.clone();
    for _ in 0..=MAX_REDIRECTS {
        let mut r = agent.get(&url).header("Accept-Encoding", "identity");
        for (k, v) in &req.headers {
            r = r.header(k, v);
        }
        if let Some(c) = &req.cookie
            && host(&url) == first_host
        {
            r = r.header("Cookie", c);
        }
        // No If-Range: servers behind one address may give the same file different
        // ETags, and would send it all again. The answer is checked instead (`same_file`).
        if from > 0 {
            r = r.header("Range", format!("bytes={from}-"));
        }
        let response = r.call().map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        if (300..400).contains(&status)
            && let Some(location) = response
                .headers()
                .get("location")
                .and_then(|l| l.to_str().ok())
        {
            url = resolve(&url, location).ok_or("a redirect to an invalid address")?;
            continue;
        }
        return Ok(response);
    }
    Err("too many redirects".into())
}

/// The host (with port) of an http(s) URL.
fn host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    rest.split(['/', '?', '#']).next()
}

/// A redirect's `Location`, relative to `base`.
fn resolve(base: &str, location: &str) -> Option<String> {
    if location.starts_with("https://") || location.starts_with("http://") {
        return Some(location.to_string());
    }
    let (scheme, rest) = base.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    if let Some(path) = location.strip_prefix("//") {
        return Some(format!("{scheme}://{path}"));
    }
    if location.starts_with('/') {
        return Some(format!("{scheme}://{host}{location}"));
    }
    let path = &rest[host.len()..];
    let path = path.split(['?', '#']).next().unwrap_or("");
    let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
    Some(format!("{scheme}://{host}{dir}/{location}"))
}

/// The first byte of `Content-Range: bytes 100-199/1000`.
fn range_start(range: &str) -> Option<u64> {
    range
        .trim()
        .strip_prefix("bytes ")?
        .split('-')
        .next()?
        .trim()
        .parse()
        .ok()
}

/// The file size in `Content-Range: bytes 100-199/1000` (none for `/*`).
fn range_total(range: &str) -> Option<u64> {
    range.rsplit_once('/')?.1.trim().parse().ok()
}

/// Whether `path` or the `.part` file for it exists.
pub fn taken(path: &Path) -> bool {
    path.exists() || part_path(path).exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// A tiny HTTP server for `body`: honours Range unless `ranges` is false, sends slowly
    /// (4 KB every 10 ms) so a test can pause midway, and reports each request's Range header.
    fn serve(body: Vec<u8>, ranges: bool) -> (String, mpsc::Receiver<Option<String>>) {
        serve_with(
            body,
            Opts {
                ranges,
                ..Opts::default()
            },
        )
    }

    #[derive(Default, Clone)]
    struct Opts {
        /// Sends parts of the file when asked.
        ranges: bool,
        /// The first request stops sending for 10 s after 100 KB.
        stall: bool,
        /// A different ETag for every request (like servers behind one address).
        etag_per_request: bool,
        /// Requests after the first get this file instead (it changed meanwhile).
        changed: Option<Vec<u8>>,
    }

    /// A tiny HTTP server: sends slowly (4 KB every 10 ms) so a test can pause midway,
    /// and reports each request's Range header.
    fn serve_with(body: Vec<u8>, opts: Opts) -> (String, mpsc::Receiver<Option<String>>) {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (tx, opts) = (tx.clone(), opts.clone());
                let (body, modified) = match &opts.changed {
                    Some(new) if n > 0 => (new.clone(), "Tue, 02 Jan 2024 00:00:00 GMT"),
                    _ => (body.clone(), "Mon, 01 Jan 2024 00:00:00 GMT"),
                };
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut range = None;
                    let mut line = String::new();
                    while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                            range = v.trim().trim_end_matches('-').parse::<usize>().ok();
                        }
                        line.clear();
                    }
                    let _ = tx.send(range.map(|r| r.to_string()));
                    let mut out = stream;
                    let (status, start) = match range {
                        Some(r) if opts.ranges => ("206 Partial Content", r),
                        _ => ("200 OK", 0),
                    };
                    let etag = if opts.etag_per_request {
                        format!("n{n}")
                    } else {
                        "v1".into()
                    };
                    let mut head = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"{etag}\"\r\nLast-Modified: {modified}\r\nConnection: close\r\n",
                        body.len() - start
                    );
                    if start > 0 {
                        head += &format!(
                            "Content-Range: bytes {start}-{}/{}\r\n",
                            body.len() - 1,
                            body.len()
                        );
                    }
                    head += "\r\n";
                    if out.write_all(head.as_bytes()).is_err() {
                        return;
                    }
                    let stall = opts.stall && n == 0;
                    for (i, chunk) in body[start..].chunks(4096).enumerate() {
                        if stall && i == 25 {
                            std::thread::sleep(Duration::from_secs(10));
                        }
                        if out.write_all(chunk).is_err() {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                });
            }
        });
        (format!("http://{addr}/file.bin"), rx)
    }

    fn body() -> Vec<u8> {
        (0..400_000u32).map(|i| (i * 7 % 251) as u8).collect()
    }

    /// A file in a fresh folder of its own, removed with the folder when dropped.
    struct Dest(PathBuf);

    impl std::ops::Deref for Dest {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for Dest {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Dest {
        fn drop(&mut self) {
            if let Some(dir) = self.0.parent() {
                let _ = fs::remove_dir_all(dir);
            }
        }
    }

    fn dest(name: &str) -> Dest {
        let dir = std::env::temp_dir().join(format!("bl-fetch-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Dest(dir.join("file.bin"))
    }

    fn download(url: String, dest: &Path) -> (Control, mpsc::Receiver<Progress>) {
        let (tx, rx) = mpsc::channel();
        let control = Control::new(move |p| {
            let _ = tx.send(p);
        });
        let req = Request {
            url,
            headers: vec![],
            cookie: None,
            dest: dest.to_path_buf(),
        };
        start(req, control.clone());
        (control, rx)
    }

    fn until(rx: &mpsc::Receiver<Progress>, f: impl Fn(&Progress) -> bool) -> Progress {
        loop {
            let p = rx
                .recv_timeout(Duration::from_secs(20))
                .expect("no progress");
            if f(&p) {
                return p;
            }
        }
    }

    #[test]
    fn downloads_a_whole_file() {
        let (url, _) = serve(body(), true);
        let dest = dest("whole");
        let (_, rx) = download(url, &dest);
        let done = until(&rx, |p| p.state != State::Progress);
        assert_eq!(done.state, State::Done);
        assert_eq!(fs::read(&dest).unwrap(), body());
        assert!(!part_path(&dest).exists());
    }

    #[test]
    fn pause_and_resume_continue_where_it_stopped() {
        let (url, ranges) = serve(body(), true);
        let dest = dest("resume");
        let (control, rx) = download(url, &dest);
        until(&rx, |p| p.received > 50_000);
        control.pause();
        // Reported at once, then again with the exact count once the thread stopped.
        until(&rx, |p| p.state == State::Paused);
        std::thread::sleep(Duration::from_millis(300));
        let kept = fs::metadata(part_path(&dest)).unwrap().len();
        assert!(kept > 0 && kept < 400_000);
        control.resume();
        let done = until(&rx, |p| p.state == State::Done);
        assert_eq!(done.total, Some(400_000));
        assert_eq!(fs::read(&dest).unwrap(), body());
        // The second request asked for the rest only.
        let asked: Vec<_> = ranges.try_iter().collect();
        assert_eq!(asked, vec![None, Some(kept.to_string())]);
    }

    #[test]
    fn resume_starts_over_when_the_server_sends_whole_files_only() {
        let (url, _) = serve(body(), false);
        let dest = dest("noranges");
        let (control, rx) = download(url, &dest);
        until(&rx, |p| p.received > 50_000);
        control.pause();
        until(&rx, |p| p.state == State::Paused);
        control.resume();
        until(&rx, |p| p.state == State::Done);
        assert_eq!(fs::read(&dest).unwrap(), body());
    }

    #[test]
    fn rapid_pause_and_resume_stay_consistent() {
        let (url, _) = serve(body(), true);
        let dest = dest("rapid");
        let (control, rx) = download(url, &dest);
        until(&rx, |p| p.received > 20_000);
        for i in 0..40 {
            control.pause();
            if i % 3 == 0 {
                std::thread::sleep(Duration::from_millis(15));
            }
            control.resume();
        }
        // Paused at the end: no report may say "downloading" after the pause.
        control.pause();
        std::thread::sleep(Duration::from_millis(400));
        let all: Vec<_> = rx.try_iter().collect();
        assert_eq!(all.last().map(|p| &p.state), Some(&State::Paused));
        std::thread::sleep(Duration::from_millis(300));
        let later: Vec<_> = rx.try_iter().collect();
        assert!(later.iter().all(|p| p.state == State::Paused), "{later:?}");
        let kept = fs::metadata(part_path(&dest)).unwrap().len();
        assert!(all.iter().chain(&later).all(|p| p.received <= kept));
        control.resume();
        until(&rx, |p| p.state == State::Done);
        assert_eq!(fs::read(&dest).unwrap(), body());
        assert!(!part_path(&dest).exists());
    }

    #[test]
    fn resume_reconnects_without_waiting_for_a_stalled_server() {
        let (url, ranges) = serve_with(
            body(),
            Opts {
                ranges: true,
                stall: true,
                ..Opts::default()
            },
        );
        let dest = dest("stall");
        let (control, rx) = download(url, &dest);
        // The file grows to 100 KB, then the server stalls.
        let part = part_path(&dest);
        while fs::metadata(&part).map_or(0, |m| m.len()) < 100_000 {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(500));
        rx.try_iter().for_each(drop);
        let started = Instant::now();
        control.pause();
        assert_eq!(until(&rx, |_| true).state, State::Paused);
        control.resume();
        until(&rx, |p| p.state == State::Done);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(fs::read(&dest).unwrap(), body());
        let asked: Vec<_> = ranges.try_iter().collect();
        assert_eq!(asked.len(), 2);
        assert!(asked[1].is_some());
    }

    /// Pauses once the file has `bytes`, then resumes once the thread has let go.
    fn pause_and_resume_at(control: &Control, dest: &Path, bytes: u64) {
        while fs::metadata(part_path(dest)).map_or(0, |m| m.len()) < bytes {
            std::thread::sleep(Duration::from_millis(10));
        }
        control.pause();
        std::thread::sleep(Duration::from_millis(300));
        control.resume();
    }

    #[test]
    fn resumes_when_the_server_gives_each_answer_another_etag() {
        let opts = Opts {
            ranges: true,
            etag_per_request: true,
            ..Opts::default()
        };
        let (url, ranges) = serve_with(body(), opts);
        let dest = dest("etags");
        let (control, rx) = download(url, &dest);
        pause_and_resume_at(&control, &dest, 50_000);
        until(&rx, |p| p.state == State::Done);
        assert_eq!(fs::read(&dest).unwrap(), body());
        let asked: Vec<_> = ranges.try_iter().collect();
        assert_eq!(asked.len(), 2);
        assert!(asked[1].is_some(), "the rest only: {asked:?}");
    }

    #[test]
    fn a_silent_server_is_replaced_without_pausing() {
        let opts = Opts {
            ranges: true,
            stall: true,
            ..Opts::default()
        };
        // Local servers answer at once: a second of silence is plenty.
        STALL_MS.store(1000, std::sync::atomic::Ordering::Relaxed);
        let (url, ranges) = serve_with(body(), opts);
        let dest = dest("silent");
        let started = Instant::now();
        let (_control, rx) = download(url, &dest);
        let mut states = Vec::new();
        loop {
            let p = rx
                .recv_timeout(Duration::from_secs(20))
                .expect("no progress");
            if p.state == State::Done {
                break;
            }
            states.push(p.state);
        }
        // About a second of silence, then a new connection for the rest.
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(states.iter().all(|s| *s == State::Progress), "{states:?}");
        assert_eq!(fs::read(&dest).unwrap(), body());
        let asked: Vec<_> = ranges.try_iter().collect();
        assert_eq!(asked.len(), 2);
        assert!(asked[1].is_some());
    }

    #[test]
    fn a_file_that_changed_meanwhile_starts_over() {
        let new: Vec<u8> = body().iter().map(|b| b.wrapping_add(1)).collect();
        let opts = Opts {
            ranges: true,
            changed: Some(new.clone()),
            ..Opts::default()
        };
        let (url, ranges) = serve_with(body(), opts);
        let dest = dest("changed");
        let (control, rx) = download(url, &dest);
        pause_and_resume_at(&control, &dest, 50_000);
        until(&rx, |p| p.state == State::Done);
        assert_eq!(fs::read(&dest).unwrap(), new);
        // The rest was asked for, then (another file) all of it.
        let asked: Vec<_> = ranges.try_iter().collect();
        assert_eq!(asked.len(), 3);
        assert!(asked[1].is_some() && asked[2].is_none(), "{asked:?}");
    }

    #[test]
    fn cancel_removes_the_partial_file() {
        let (url, _) = serve(body(), true);
        let dest = dest("cancel");
        let (control, rx) = download(url, &dest);
        until(&rx, |p| p.received > 50_000);
        control.pause();
        until(&rx, |p| p.state == State::Paused);
        control.cancel();
        until(&rx, |p| p.state == State::Cancelled);
        // Pause and resume do nothing once cancelled.
        control.resume();
        std::thread::sleep(Duration::from_millis(300));
        assert!(rx.try_iter().next().is_none());
        assert!(!part_path(&dest).exists() && !dest.exists());
    }

    #[test]
    fn redirects_resolve_and_ranges_parse() {
        assert_eq!(
            resolve("https://a.test/x/y?q", "/z").as_deref(),
            Some("https://a.test/z")
        );
        assert_eq!(
            resolve("https://a.test/x/y", "z").as_deref(),
            Some("https://a.test/x/z")
        );
        assert_eq!(
            resolve("https://a.test/x", "//b.test/q").as_deref(),
            Some("https://b.test/q")
        );
        assert_eq!(
            resolve("https://a.test/x", "http://c.test/").as_deref(),
            Some("http://c.test/")
        );
        assert_eq!(host("https://a.test:8080/x"), Some("a.test:8080"));
        assert_eq!(range_start("bytes 100-199/1000"), Some(100));
        assert_eq!(range_total("bytes 100-199/1000"), Some(1000));
        assert_eq!(range_total("bytes 100-199/*"), None);
    }
}
